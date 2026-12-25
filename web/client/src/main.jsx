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
import { createRequestActions, createRequestHistory, retiredOpen } from "./request-history.js";
import { reveal as revealIn } from "./reveal.js";
import { FAUCET_WELCOME_KEY, TIP_BATCH_KEY } from "./wallet-metadata.js";
import { createGivenGiftStore } from "./given-gifts.js";
import { milestone } from "./metrics.js";
import { drawQr, drawn, qrShield } from "./qr-draw.js";
import { useCopyToClipboard } from "./components/interior/copy-button";
import { Modal } from "./components/interior/modal";
import { FloatingLabelInput } from "./components/interior/floating-label";
import { CollapsibleBanner } from "./components/interior/collapsible-banner";
import { TipBatch } from "./tip-batch.jsx";
import { MAX_TIP_RECIPIENTS, readTipBatch, tipBatchTotal } from "./tip-batch.js";
import { Popover } from "./components/interior/popover";
import { PRESS, PressDepth, usePressDepth } from "./components/interior/press-depth";
import { SegmentedControl } from "./components/interior/segmented-control";
import { ActivityTabs } from "./activity-tabs.jsx";
import { readTheme, saveTheme, watchSystemTheme } from "./theme.js";
import { SlideToConfirm } from "./components/interior/slide-to-confirm";
import { MnemonicInput } from "./mnemonic-input.jsx";
import { Login } from "./login.jsx";
import { REPORT, ReportPage, ReportScreen, useReportStatus } from "./report.jsx";
import { GATED, WELCOME_RETRY, askCreate, solve } from "./captcha.js";
import { useFaucetOffers, useFaucetStalled } from "./faucet.jsx";
import { createFaucetHistory } from "./faucet-history.js";
import { faucetAskHeld, faucetAskStalled } from "./faucet-asks.js";
import { useFaucetAsks } from "./use-faucet-asks.js";
import { useFaucetTab } from "./use-faucet-tab.js";
import { isoTime, timeAgo, timeAgoAt } from "./time-ago.js";
import { contactRequestRows, paidIntroducedRows, requestMeta, requestTitle } from "./contact-requests.js";
import { ACTIVITY_CHIPS, activityChips, activityFilterValue, activityKind, activityMatches, activityTyped, dropSettled, dropUnsettled, faucetAskState, pendingGroup, pendingRows, sendingLabel, sendingRowLabel, sendingRows, sendingView, settleSending, waitingOnYou } from "./activity-view.js";
import { Collapse, FADE, Fade, IN, OUT, SPRING, Swap } from "./motion.jsx";
import { claimWithdrawals, createWithdrawalDrafts, createWithdrawalTokens, isPostAddress, ADDRESS_USED_WARNING, postIntent, postText, settleTokens, tokenLocks, withdrawWithTokens, withdrawalCheckDue, withdrawalFee, withdrawalLabel, withdrawalMemo, withdrawalRefusal, withdrawalWindowNotice } from "./withdraw.js";
import { accountUsedUp, beginWithdrawSignIn, forgetWithdrawSignIn, lightningOnly, needsPost, offeredProviders, readWithdrawReturn, signedInBack, usedUpMessage, WITHDRAW_FRAGMENT_KEYS, withdrawReturn } from "./withdraw-sign-in.js";
import { SignInUnlock } from "./withdraw-unlock.jsx";
import { LIGHTNING_CHECK_MS, isLightningInvoice, lightningAddress, lightningAddressRange, lightningLabel, lightningMemo, lightningRefusal, lightningTotalRefusal, openLightning } from "./lightning.js";
import { routeReceived } from "./received-notice.js";
import { ActivityLayout, Balance, BackupWordsButton, BoxFrame, CARD_AMOUNT_SIZE, CLOSE_ICON, EXPLORE_ICON, EmptyState, ExplorerLink, FlatClose, HISTORY_ICON, NoTransactions, PERSON_ICON, TABS, TEXT_ACTION, TextAction, WalletFrame, WalletHome, formatBtc, pickFile, useBox, useEscapeToClose, useFit, useYieldingTop } from "./shell.jsx";
import { useBackSteps } from "./screen-history.js";

const CardActionHost = createContext(null);
const MyCardOpen = createContext(false);

function CardAction({ children }) {
  const host = useContext(CardActionHost);
  const present = useIsPresent();
  return present && host ? createPortal(children, host) : present ? children : null;
}
import { afterBackgroundClaim, confirmedRoute, ARRIVING_TIP, ARRIVING_TIP_NOTE, arrivingTipRows, markArrivingTips, CLAIM_ROW_STATES, CLAIMED_TIP, claimActivityNote, claimableTips, FRAGMENT_KEYS, TIP_CHECK_MS, TIP_WATCH_FOR_MS, TIP_WATCH_MS, TOP_UP_MS, claim as claimTips, claimLanded, claimSummary, closedClaimRow, FAUCET_AFTER_LINK, faucetAfterLink, handleFromInput, isClaimLink, linkAndClaim, collecting, linkedTo, markTips, namesErrorMessage, notLinkedMessage, noXAccount, PAYOUT_CHECK_MS, receivedTipLabel, releases, rememberProfile, RESTORE_KEY, restoreAnswered, restoreDone, restoredHandles, restoreOpen, restoreRecovery, restoreQuestion, restoreSaved, restoreShown, RESTORE_UNSAVED, savedProfile, beginSignIn, takeSignInBegun, rowSettled, settled, signInMessage, signInReturn, tipExpiry, tipFromLink, tipLabel, tipLinkHandle, tipHandles, tippedHandles, tipProfile, tipProfiles, tipRevocable, tipState, tipSuggestions, topUpLow, unlinked, WALLET_CHANGED, coinsToCheck, withClaim, withListedPayouts, withPayouts, withReceived, accountHandles, alreadyLinkedMessage, isAccountId, LINK_CAP_MESSAGE, linkedAccount, linkFull, linkPrivacy, markReceivedTips, prunedTipSentTimes, tipSentTimes, withTipSentTimes, MAX_LINKED_HANDLES, overCapMessage, payoutEntries, restoreOverCap, RESTORE_TOO_MANY, typedHandles, changedXContactBook, contactHandle, savedXContactBook, withXContacts, withoutXContact, xContactBook, xContacts } from "./tips.js";

const metadata = wallet.metadata;
// The network's names service, for tips to X handles, where network.json
// names one; null otherwise, and then nothing of tips shows.
const NAMES = wallet.names?.available ? wallet.names : null;
// The X handles a wallet's saved X contacts start with (tips.js,
// `STARTER_X_HANDLES`), as `xContacts` reads them.
const starterXContacts = () => xContacts(null);
// The X handles this wallet saved as contacts, with what it keeps beside
// them, in one value written whole (`{ contacts, removed, list }`; tips.js,
// `xContactBook`): `contacts` (`[{ handle, name? }]`, `handle` in the case
// it was saved in), listed in Contacts, Send to and Send to multiple
// recipients; `removed`, the handles it removed and has not saved since,
// left out of Send's lists though it tipped them; and `list`, the tip list
// whose offer to save its handles was taken or dismissed, never offered
// again. Kept with the wallet's other browser metadata, not in its keyfile
// or backup: a wallet with none saved yet lists the starters
// (`starterXContacts`).
const X_CONTACTS_KEY = "glass_x_contacts";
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
// When each claimed tip was sent, by the address the claim named for its
// payout (tips.js, `tipSentTimes`): the tip service's `tipped_at`, kept when
// a claim or a sync lists the handle's tips, display only, so a received
// tip's row shows when it was tipped rather than when it was claimed. Kept
// with the wallet's other browser metadata, not in its keyfile or backup:
// another browser or a restore shows the payout's arrival time instead.
const TIP_SENT_KEY = "glass_x_tip_sent";
// Set in this tab while an X sign-in it started is under way, to the wallet
// it was started for (`view`: its view token, wallet-view.js, public values
// that name its identity and its keyfile's instance) and the origin of the
// names service it was started at (`names`): the sign-in's return
// (`#names=…`) is taken up at once only by the tab that asked for it, only
// for that wallet, no other copy of it installed since in any tab (every
// names call of the return is bound to that view, and refused otherwise),
// and only while the app's names service is that one still, so that its
// one-time code goes to no other. A return in another tab (a phone's X app
// often opens it in a new one) has no mark: the browser-wide record begun
// beside it (tips.js, `SIGN_IN_BEGUN_KEY`) names only the names service, so
// such a return sends its code there but is linked only once the user says
// so, as a link from elsewhere is.
const SIGN_IN_KEY = "glass_names_sign_in";
// Set once the line offered after a tip is sent with no X handle linked
// ("Link your X account to receive tips") is dismissed: it is not offered
// again in this browser. Not the wallet's: kept in `localStorage`.
const TIP_LINK_PROMPT_KEY = "glass_tip_link_prompt_dismissed";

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
// `[{ request, address, amount, memo, created, retired? }]` (`retired`: asked
// of a contact instead, `retiredOpen`). How each stands is the wallet's to
// say (`requestStatus`), not kept here; an entry an earlier
// version saved may still carry its own `paid` and `payments`, unread.
const REQUESTS_KEY = "glass_requests";
// The request Request shows, kept across tabs and reloads (its `request`).
const SHOWN_REQUEST_KEY = "glass_shown_request";
// Who this wallet paid, for Activity's rows once the request it paid is
// gone: `{ [address hex]: contact id, or "faucet" }`, the newest 200. The
// contacts themselves are the wallet's. A gift claimed into this wallet
// marks the coin its sweep paid, `{ "coin:<coin>": "gift" }`, so its row
// reads Gift claimed.
const PAYEES_KEY = "glass_payees";
const PAYEES_KEPT = 200;
// The labels the user gave Activity's payment rows, one entry each
// (`entryKey`): `{ "coin:<coin>" | "gift:<address>": text }`, the newest
// 200. Not the names given to mailboxes, which `PAYEES_KEY` keeps.
const ENTRY_LABELS_KEY = "glass_entry_labels";
const ENTRY_LABELS_KEPT = 200;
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
// Every gift record stored in this browser, whatever its age: what a claim
// asks whose gift it is (`givenBy`, `takeBackSettled`), since a take-back
// still being credited outlives Activity's 7 days.
function allGifts() {
  const carried = new Map((wallet.carriedGifts?.() ?? []).map((g) => [g.secret, g.status]));
  return givenGiftStore.list()
    .map((g) => (GIFT_RANK.indexOf(carried.get(g.secret)) > GIFT_RANK.indexOf(g.status) ? { ...g, status: carried.get(g.secret) } : g));
}
// The gifts Activity lists: a received one drops away after 7 days.
function readGifts() {
  return allGifts().filter((g) => g.status !== "claimed" || !giftOld(g));
}
const GIFT_CHECK_MS = 20000;
const WALLET_EVENT_REFRESH_DELAY_MS = 300;
const WALLET_FALLBACK_POLL_MS = 60000;
// How long the notice of a payment received elsewhere than in Activity stays.
const NOTICE_MS = 5000;
const PRICE_POLL_MS = 60000;
const MAX_SATS_DIGITS = 10;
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

// Change the claimed tips' sent times saved for the wallet `view` names
// (its view token): `change` (tips.js, `withTipSentTimes`,
// `prunedTipSentTimes`) maps them as saved now, read inside that wallet's
// metadata transaction, refused once that wallet is not the one open, so a
// time listed for one wallet is never written into another's. Written only
// when it changes; resolves the times saved.
function changeTipSentTimes(view, change) {
  return metadata.bind(view.identity).transact((tx) => {
    const before = tipSentTimes(tx.getItem(TIP_SENT_KEY));
    const after = change(before);
    if (after !== before) tx.setItem(TIP_SENT_KEY, JSON.stringify(after));
    return after;
  }, view);
}

// Change the X contacts the wallet `view` names (its view token,
// wallet-view.js) saved: `change` (tips.js, `withXContacts`,
// `withoutXContact`) maps the list as saved now, read inside that wallet's
// metadata transaction, to the list to save, refused once that wallet is
// not the one open, so a handle saved or removed for one wallet never
// changes another's. A saved value that cannot be read is not written
// over: the change is refused. The same write keeps the handles taken off
// as removed, and those saved as not, and with `list` (a tip list's id)
// marks that list's offer to save its handles as answered: one value
// (`X_CONTACTS_KEY`), so a failed write changes none of them. With
// `handles` too (the offer's recipients), the list is marked only once,
// after this change, every one of them is saved, decided on the list this
// transaction writes: of two saves made at once, each of one handle, the
// later marks it, whichever it is. `list` is
// kept only while it is the tip list saved now (`TIP_BATCH_KEY`, read in
// the same transaction): an answer from an older list, left open in
// another tab after that list was cleared and another paid, still saves
// its handles but does not undo the newer list's answer. A saved list that
// cannot be read leaves `list` as it was. Resolves the list saved.
function changeXContacts(view, change, list, handles) {
  return metadata.bind(view.identity).transact((tx) => {
    const book = xContactBook(tx.getItem(X_CONTACTS_KEY));
    if (!book) throw new Error("Your saved X contacts could not be read");
    const contacts = change(book.contacts);
    const answered = list && savedTipListId(tx) === list && (!handles || allXSaved(contacts, handles));
    const changed = changedXContactBook(book, contacts, answered ? list : book.list);
    if (changed !== book) tx.setItem(X_CONTACTS_KEY, JSON.stringify(savedXContactBook(changed)));
    return changed.contacts;
  }, view);
}

// Whether every handle of `handles` is among the X contacts `contacts`.
function allXSaved(contacts, handles) {
  return handles.every((handle) => contacts.some((c) => c.handle === handle));
}

// The id of the tip list saved in the wallet metadata transaction `tx`
// holds (`TIP_BATCH_KEY`), or null where none is saved or it cannot be read.
function savedTipListId(tx) {
  try {
    return readTipBatch(tx.getItem(TIP_BATCH_KEY))?.draft.id ?? null;
  } catch {
    return null;
  }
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
// was paid at (`mailbox:<hex>`). Such a name is read wherever it names a
// payment, but the app gives none: Activity labels a payment's
// entry instead (`useEntryLabels`). Whom a payment to a contact went to is the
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

// Activity's entry labels (`ENTRY_LABELS_KEY`), and `label` to give one
// (`key`, an `entryKey`) its text, or take it away with an empty one. A
// change goes into the wallet's app data at once (`syncAppData`), not at the
// next background cycle: each page load puts that blob back, local labels
// winning, so a removal the blob had not taken yet would bring the label back.
function useEntryLabels() {
  const [labels, setLabels] = useState(() => readJson(ENTRY_LABELS_KEY, {}));
  const label = useCallback((key, text) => {
    if (!metadata.identity || !key) return;
    metadata.bind().transact((view) => {
      const saved = JSON.parse(view.getItem(ENTRY_LABELS_KEY) ?? "{}");
      // A label given again is the newest.
      const rest = Object.entries(saved).filter(([k]) => k !== key);
      const next = Object.fromEntries((text ? [...rest, [key, text]] : rest).slice(-ENTRY_LABELS_KEPT));
      const changed = JSON.stringify(next) !== JSON.stringify(saved);
      if (changed) view.setItem(ENTRY_LABELS_KEY, JSON.stringify(next));
      setLabels(next);
      return changed;
    }).then((changed) => changed && wallet.syncAppData()).catch(() => {});
  }, []);
  useStoredBy(ENTRY_LABELS_KEY, setLabels, {});
  return [labels, label];
}

// The key of a payment row's entry label: its coin, which a payment keeps
// from its preconfirmed row to its settled one, or a gift's address, which
// a restore keeps (its record's id is this browser's). None for a queued
// payment, not made yet, nor for a gift until it is known paid (it is no
// payment till then) or while its address is not known.
function entryKey(tx) {
  if (tx.queued) return null;
  if (tx.gift) return tx.giftFunded && typeof tx.gift.address === "string" && tx.gift.address ? `gift:${tx.gift.address}` : null;
  return typeof tx.coin === "string" && tx.coin ? `coin:${tx.coin}` : null;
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

// A list editor's text as its entries: those finished by a line break or a
// comma (`done`), or by a space too (`spaces`), and the one still being
// typed (`draft`).
function listParts(text, { spaces = false } = {}) {
  const raw = String(text ?? "");
  if (standaloneEntry(raw)) return { done: [], draft: raw };
  const parts = raw.split(spaces ? /[\s,]+/ : /\r\n?|\n|,/);
  const draft = parts.pop().trimStart();
  return { done: parts.map((part) => part.trim()).filter(Boolean), draft };
}

// A link's `key`: in its fragment (`#pay=…`), which never reaches a server,
// or in its query, as links handed out before carry it.
function linkParam(url, key) {
  return new URLSearchParams(url.hash.slice(1)).get(key) ?? url.searchParams.get(key);
}

function protocolPayload() {
  // A tip link, /#tip=@handle: Send opens with the handle filled in, in
  // the case the link writes it (read lowercased for lookups).
  const tip = NAMES && tipLinkHandle(location.href, location.href);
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
  // The entry keeps its state: a screen's marker (screen-history.js) stays.
  // The whole address, as a path alone that starts `//` (`//index.html`,
  // which the server serves) would name another host. A browser that
  // refuses the change (Safari can throw a SecurityError) leaves the payload
  // in the address bar, which the page has read already.
  try {
    history.replaceState(history.state, "", url.href);
  } catch {}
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
// The withdrawal each wallet left at its post step, to fill Send in again
// when the page is (withdraw.js `createWithdrawalDrafts`).
const withdrawalDrafts = createWithdrawalDrafts({ storage: localStorage });
// The kept tokens of `gate`, brought in line with what the wallet `view`
// names knows. A Lightning payment recorded and never made would keep its
// token for nothing: it is dropped first, wherever one can have a token.
const settleWithdrawalTokens = async (view, gate) => {
  const owner = ownerOf(view);
  if (withdrawalTokens.reserved(owner, gate).length || (gate.signin && withdrawalTokens.all(owner, gate).length)) await wallet.lightning.releaseUnpaid?.(view).catch(() => {});
  return settleTokens({ tokens: withdrawalTokens, owner: ownerOf(view), gate, used: (token) => wallet.withdrawals.used(view, token), lock: tokenLock, held: tokenHeld });
};

function historyDescription(tx) {
  // A send still with the wallet says so ("Sending…"), nothing else.
  if (tx.sending) return tx.memo;
  if (tx.tip?.status) return tipState(tx.tip);
  if (tx.receivedTip) return [tx.receivedTip.claimed ? CLAIMED_TIP : "", tx.memo && !isCrypticPaymentString(tx.memo) ? tx.memo : ""].filter(Boolean).join(" · ");
  // The bridge will not take this claim's token and none is kept to try:
  // the row says what finishes it, and offers it.
  if (tx.withdrawal?.needsToken) return tx.withdrawal.needsSignIn ? "A sign-in is needed to finish this" : "A post on X is needed to finish this";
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
  // A queued row is a payment not sent yet: it says so, and to whom (the
  // contact whose card it pays, else the start and end of its request).
  if (tx.status === "QUEUED") {
    const address = tx.queued?.address;
    const to = tx.queuedTo || (address?.length > 21 ? shortAddress(address) : address);
    return to ? `Queued payment to ${to}` : "Queued payment";
  }
  // A send still with the wallet reads as its own row will: a tip's label,
  // else Sending to whom Send named it for (`sendingRowLabel`).
  if (tx.status === "SENDING") return sendingRowLabel(tx);
  if (tx.tip) return tipLabel(tx.tip);
  if (tx.receivedTip) return receivedTipLabel(tx.receivedTip);
  if (tx.status === "GIFT") return tx.gift.status === "claimed" ? (tx.giftTakenBack ? "Gift taken back" : "Gift received") : tx.giftHere === false ? "Gift from before a restart" : tx.gift.status === "not_ready" ? "Gift on its way" : "Gift link";
  if (tx.withdrawal) return withdrawalLabel(tx.withdrawal);
  if (tx.lightning) return lightningLabel(tx.lightning);
  const recipient = nameOf?.(tx);
  // A payment the wallet recorded went to nobody (one request several
  // contacts sent, say) names none of them.
  if (tx.status === "PENDING" && tx.direction === "OUTGOING") {
    const address = tx.counterparty || tx.recipientMailbox;
    const destination = recipient || (address?.length > 21 ? shortAddress(address) : address);
    return sendingLabel(destination);
  }
  if (tx.paidRequest) return tx.paidRequest.kind === "sent" ? `${tx.paidRequest.name} paid your request` : tx.paidRequest.name ? `Paid ${tx.paidRequest.name}'s request` : "Paid a request";
  if (tx.status === "PRECONFIRMED") return recipient ? `Preconfirmed from ${recipient}` : "Preconfirmed";
  if (tx.status === "PENDING") return "Pending";
  if (tx.giftReturned) return "Gift returned";
  if (tx.giftClaimed) return "Gift claimed";
  // One of this wallet's own requests, paid: by whom where the wallet names
  // the payer (`payer`: the contact that told it it paid), never by a name
  // the request's address has here, nor by an attached card's holder.
  if (tx.ownRequest) return tx.payer != null && recipient ? `Request paid by ${recipient}` : "Request paid";
  if (recipient) return tx.direction === "INCOMING" ? `Received from ${recipient}` : `Paid ${recipient}`;
  if (tx.direction === "INCOMING") return "Received";
  // A payment to nobody the wallet can name says the address it paid.
  return tx.counterparty ? `Sent to ${tx.counterparty.length > 21 ? shortAddress(tx.counterparty) : tx.counterparty}` : "Sent";
}

// Activity's filters, and what each says when it leaves nothing.
const ACTIVITY_FILTERS = [
  { value: "all", label: "All", empty: "No transactions yet" },
  { value: "sent", label: "Sent", empty: "No sent payments yet", emptyTyped: "Nothing sent" },
  { value: "received", label: "Received", empty: "No received payments yet", emptyTyped: "Nothing received" },
  { value: "pending", label: "Pending", empty: "Nothing pending", emptyTyped: "Nothing pending" },
];
// Pending's two groups, and their headings.
const PENDING_HEADINGS = { you: "Waiting on you", others: "Waiting on others" };

// A heading in Activity's list: Pending's groups, in the app's heading
// style at 15px. Waiting on others is a section of its own after Waiting on
// you: a clock before its name, and, below rows (not `first`), more space
// and a hairline above it, in place of the line under the row before
// (`data-section`, which `HistoryRow` reads).
function ListHeading({ group, first }) {
  const others = group === "others";
  return (
    <motion.li {...FADE} data-section={group} className={`px-3.5 pb-1.5 text-[15px] font-semibold leading-5 ${others && !first ? "mt-2 border-t border-black/15 pt-3.5 dark:border-white/20" : "pt-3"}`}>
      <h2 className="flex items-center gap-1.5">
        {others && <Icon path={CLOCK_ICON} className="size-4 shrink-0" />}
        {PENDING_HEADINGS[group]}
      </h2>
    </motion.li>
  );
}

// The filter row above Activity's list (`ActivityTabs`) and, under Sent,
// Received and Pending, one short line under it with the type filter at its
// end (`TypeFilter`, over the types `activityChips` offers), left out where
// only All is offered. `chosen`: the types chosen, none for every type.
function ActivityFilter({ value, onChange, waiting = 0, chips = [], chosen = [], onChips }) {
  return (
    <div className="shrink-0 pb-2">
      <ActivityTabs label="Filter activity" options={ACTIVITY_FILTERS} value={value} onChange={onChange} waiting={waiting} />
      <AnimatePresence initial={false}>
        {chips.length > 1 && (
          <Collapse key="types">
            <div className="flex min-h-8 items-end justify-end pt-3">
              <TypeFilter types={chips} value={chosen} onChange={onChips} />
            </div>
          </Collapse>
        )}
      </AnimatePresence>
    </div>
  );
}

const FILTER_ICON = "M440-160q-17 0-28.5-11.5T400-200v-240L168-736q-15-20-4.5-42t36.5-22h560q26 0 36.5 22t-4.5 42L560-440v240q0 17-11.5 28.5T520-160h-80Zm40-308 198-252H282l198 252Zm0 0Z";

// Activity's type filter: a quiet Filter, which reads "Filter · 2" while
// two types are chosen (`value`), so the line never grows past one, and
// opens a menu of checkboxes: All types, which clears every choice, and
// `types` (All aside), each ticked on or off with the menu left open, so
// several can be chosen; while any is chosen the menu ends in an underlined
// Clear all, which clears them and closes it. Its accessible name names the
// types chosen. Escape and a tap outside close it.
function TypeFilter({ types, value, onChange }) {
  const [open, setOpen] = useState(false);
  const trigger = useRef(null);
  const first = useRef(null);
  const chosen = types.filter((type) => type.value !== "all" && value.includes(type.value));
  const options = [{ value: "all", label: "All types" }, ...types.filter((type) => type.value !== "all")];
  const checked = (option) => (option.value === "all" ? chosen.length === 0 : value.includes(option.value));
  const tick = (option) => {
    if (option.value === "all") onChange([]);
    else onChange(value.includes(option.value) ? value.filter((type) => type !== option.value) : [...value, option.value]);
  };
  // Clear all closes the menu: the focus goes back to Filter.
  const clearAll = () => {
    onChange([]);
    setOpen(false);
    trigger.current?.focus({ preventScroll: true });
  };
  // Arrows, Home and End move between the menu's items.
  const move = (event) => {
    const items = [...event.currentTarget.querySelectorAll('[role="menuitemcheckbox"], [role="menuitem"]')];
    const at = items.indexOf(document.activeElement);
    const next = { ArrowDown: at + 1, ArrowUp: at - 1, Home: 0, End: items.length - 1 }[event.key];
    if (next === undefined) return;
    event.preventDefault();
    items[(next + items.length) % items.length]?.focus();
  };
  return (
    <div className="flex items-center justify-end">
      <Popover
        label="Filter by type"
        open={open}
        onOpenChange={setOpen}
        side="bottom"
        align="end"
        offset={8}
        initialFocus={first}
        className="w-[160px] p-1!"
        trigger={
          <button
            ref={trigger}
            type="button"
            aria-haspopup="menu"
            aria-expanded={open}
            aria-label={chosen.length ? `Filter by type: ${chosen.map((type) => type.label).join(", ")}` : "Filter by type"}
            className={`flex h-6 items-center gap-1 text-[13px] font-medium ${chosen.length ? "text-black dark:text-white" : "text-black/50 dark:text-white/50"}`}
          >
            <Icon path={FILTER_ICON} className="size-[16px]" />Filter{chosen.length > 0 && <span className="tabular-nums">{` · ${chosen.length}`}</span>}
          </button>
        }
      >
        <div role="menu" aria-label="Filter by type" onKeyDown={move} className="flex flex-col">
          {options.map((option, i) => (
            <button
              key={option.value}
              ref={i === 0 ? first : undefined}
              type="button"
              role="menuitemcheckbox"
              aria-checked={checked(option)}
              onClick={() => tick(option)}
              className="flex h-8 items-center justify-between gap-3 rounded-[7px] px-2.5 text-left text-[14px] font-medium outline-none hover:bg-black/5 focus-visible:bg-black/5 dark:hover:bg-white/10 dark:focus-visible:bg-white/10"
            >
              {option.label}
              {checked(option) && <Icon path={CHECK_ICON} className="size-[16px]" />}
            </button>
          ))}
          {chosen.length > 0 && (
            <button
              type="button"
              role="menuitem"
              onClick={clearAll}
              className="mt-1 flex h-8 items-center rounded-[7px] border-t border-black/10 px-2.5 text-left text-[14px] font-medium underline underline-offset-2 outline-none hover:bg-black/5 focus-visible:bg-black/5 dark:border-white/15 dark:hover:bg-white/10 dark:focus-visible:bg-white/10"
            >
              Clear all
            </button>
          )}
        </div>
      </Popover>
    </div>
  );
}

// Activity's heading: its title, Search and Explorer; while `search` is
// open (a string, what is typed), a search field and its Close in their
// place. Close clears the search and puts the title back. `onSearch`: null
// where there is nothing to search.
function ActivityHeader({ search, onSearch }) {
  const field = useRef(null);
  // Focused in the tap that opens it, keyboard and all (iOS raises the
  // keyboard only for a focus within the tap).
  const open = () => {
    flushSync(() => onSearch(""));
    field.current?.focus({ preventScroll: true });
  };
  if (search === null || !onSearch) return (
    <header className="flex shrink-0 items-center justify-between pb-2">
      <h1 className="text-xl font-bold">Activity</h1>
      <div className="flex items-center gap-1">
        {onSearch && (
          <PressDepth depth={0} aria-label="Search activity" onClick={open} className="h-7! w-7! border-0! px-0!">
            <Icon path={SEARCH_ICON} className="size-[20px]" />
          </PressDepth>
        )}
        <ExplorerLink />
      </div>
    </header>
  );
  return (
    <header className="flex h-9 shrink-0 items-center gap-1 pb-2">
      {/* A bordered box, its outline doubled while typed in. */}
      <div className="flex h-7 min-w-0 flex-1 items-center gap-2 rounded-lg border border-black pl-2.5 pr-1 focus-within:shadow-[inset_0_0_0_1px_currentColor] dark:border-white">
        <Icon path={SEARCH_ICON} className="size-[18px] shrink-0" />
        <input
          ref={field}
          type="text"
          aria-label="Search activity"
          placeholder="Name, @handle, memo, amount or address"
          autoCapitalize="none" autoComplete="off" spellCheck={false} enterKeyHint="search"
          value={search}
          onChange={(event) => onSearch(event.target.value)}
          onKeyDown={(event) => {
            if (event.key !== "Enter" || event.nativeEvent.isComposing) return;
            event.preventDefault();
            event.currentTarget.blur();
          }}
          className="h-full min-w-0 flex-1 bg-transparent text-[14px] outline-none"
        />
      </div>
      {/* As tall as the field: the title row keeps its height. */}
      <div className="flex h-7 items-center">
        <FlatClose label="Close search" onClick={() => onSearch(null)} />
      </div>
    </header>
  );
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
// a contact asked, the faucet's page opened): the first row of the list card
// on show, which opens to make room and closes as it goes, and goes by
// itself. A view with no list card has it float over the
// bottom of the pane instead, taking the taps only on itself. With `onOpen`
// a tap opens Activity.
const NoticeContext = createContext({ message: null, claim: () => () => {} });

// A list card's slot for the notice: it says where one belongs, and the
// floating one stands down while a card has it.
function CardNotice() {
  const { message, claim } = useContext(NoticeContext);
  useEffect(claim, [claim]);
  return <CardMessage message={message} />;
}

function ReceivedNotice({ text, onOpen, onDismiss, inline = false }) {
  const reduced = useReducedMotion();
  const slide = reduced || inline ? 0 : 12;
  const body = (
    <>
      <span className="min-w-0 flex-1 truncate">{text}</span>
      {onOpen && <span className="shrink-0 text-[12px] font-normal">Activity ›</span>}
    </>
  );
  return (
    <motion.div
      initial={{ opacity: 0, y: slide }}
      animate={{ opacity: 1, y: 0 }}
      exit={{ opacity: 0, y: slide }}
      transition={SPRING}
      role="status"
      className={`flex items-center rounded-[11px] border border-black bg-white shadow-[0_4px_10px_-8px_rgba(28,25,23,0.45)] dark:border-white dark:bg-black ${inline ? "" : "absolute inset-x-0 bottom-4 z-30"}`}
    >
      {onOpen ? (
        <button type="button" onClick={onOpen} aria-label={`${text}. Open Activity`} className="flex min-w-0 flex-1 items-center gap-2.5 p-2.5 text-left text-[14px] font-medium">
          {body}
        </button>
      ) : (
        <div className="flex min-w-0 flex-1 items-center gap-2.5 p-2.5 text-[14px] font-medium">{body}</div>
      )}
      <button type="button" onClick={onDismiss} aria-label="Dismiss" className="grid size-[26px] shrink-0 place-items-center">
        <Icon path={CLOSE_ICON} className="size-[12px]" />
      </button>
    </motion.div>
  );
}

// Whether a wallet call here has waited a while for the wallet's lock,
// which another tab holds (client-wallet.js, `walletBusy`). A browser can
// freeze a hidden tab while it holds it (Android does), and then every call
// here waits until that tab is shown again: said, rather than left to look
// like a hang.
function useWalletBusy() {
  const [busy, setBusy] = useState(() => wallet.walletBusy?.now() ?? false);
  useEffect(() => {
    const unsubscribe = wallet.walletBusy?.subscribe(setBusy);
    setBusy(wallet.walletBusy?.now() ?? false);
    return unsubscribe;
  }, []);
  return busy;
}

const WALLET_BUSY = "The wallet is busy in another tab. Switch to that tab or close it to continue.";

// While the wallet is busy in another tab, gone once this tab has the
// wallet. In the flow, never over the page: the wallet's frame shows it
// just above the tab bar (`notice` on `WalletFrame`), where it takes room
// from the pane and leaves the title, ×, slide and tabs clear; the screens
// without that frame (the login, a gift's landing) show it above their
// content. It opens and closes rather than popping in.
function WalletBusyNotice({ className = "" }) {
  const busy = useWalletBusy();
  return (
    <AnimatePresence initial={false}>
      {busy && (
        <Collapse key="busy">
          <div className={className}>
            <div role="status" className="flex items-center gap-2.5 rounded-[11px] border border-black bg-white p-2.5 text-[14px] font-medium dark:border-white dark:bg-black">
              <Icon path={HOURGLASS_ICON} className="size-[20px] shrink-0" />
              <span className="min-w-0 flex-1">{WALLET_BUSY}</span>
            </div>
          </div>
        </Collapse>
      )}
    </AnimatePresence>
  );
}

// "Reading request…", or what it waits for while the wallet is busy in
// another tab.
function ReadingRequest() {
  return useWalletBusy() ? "Waiting for the wallet in another tab…" : "Reading request…";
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
  // `begun`: the names origin a sign-in begun in any tab of this browser in
  // the last `SIGN_IN_BEGUN_MS` was begun at (`signInWithX`), or null; read,
  // and used up, only by a sign-in's return, so that the wallet opened in
  // another tab meanwhile leaves it for the return. It is not `started`:
  // it names no wallet, so a return taken up by it is asked before linking.
  let begun = null;
  try { begun = takeSignInBegun(localStorage, Date.now(), !!returned); } catch {}
  if (returned) pendingClaim = { returned, started, begun };
  else if (isClaimLink(location.hash)) pendingClaim = { start: true };
}
// A sign-in for withdrawals coming back (`#withdraw=…`, withdraw-sign-in.js),
// read before the address bar is cleared; taken up once a wallet is open
// (`resumeWithdrawal`). Its pass is kept here alone until then.
let pendingWithdrawReturn = null;
try { pendingWithdrawReturn = readWithdrawReturn({ hash: location.hash, session: sessionStorage, local: localStorage }); } catch {}
// The address the page was opened at, link and all: a load again that the
// boot asks for itself puts it back first (`loadAgain`), so a link taken
// out of the address bar below is read again, not lost.
const openedHref = location.href;
const loadAgain = () => {
  try { history.replaceState(null, "", openedHref); } catch {}
  location.reload();
};
// A contact card's link (`#contact=…`): Add contact with it, once a wallet is open.
let pendingProtocolContact = linkParam(new URL(location.href), "contact")?.trim() || null;
let pendingProtocolPayment = protocolPayload();
// Kept here until a wallet is open to take them.
clearProtocolPayload(giftKept ? ["pay", "gift", "contact"] : ["pay", "contact"]);
// The tip, claim and sign-in fragments, where tips are on.
if (NAMES) clearProtocolPayload(FRAGMENT_KEYS);
if (pendingWithdrawReturn) clearProtocolPayload(WITHDRAW_FRAGMENT_KEYS);
// The Report an issue link (`/#report`), where the wallet server takes
// reports (report.jsx): the page opens over the login screen or the wallet.
// It carries nothing else; it is taken out of the address bar as it is read.
// The Settings row and the login link show only once the server says it
// takes reports (`useReportStatus`); the link opens the page regardless,
// which then says when reports are off.
const useReportsOn = REPORT ? () => useReportStatus()?.enabled === true : () => false;
const isReportLink = (href) => new URLSearchParams(new URL(href).hash.slice(1)).has("report");
const pendingReport = Boolean(REPORT) && isReportLink(location.href);
if (pendingReport) clearProtocolPayload(["report"]);
// Told when the link is opened on a page already loaded (the App's).
const reportLinkListeners = new Set();
// A link to this page that differs only in its fragment (`#pay=…`,
// `#gift=…`) does not load it again by itself: it is read as it loads.
addEventListener("hashchange", (event) => {
  if (protocolPayload() || giftFromLink(location.href) || linkParam(new URL(location.href), "contact")) location.reload();
  else if (NAMES && (isClaimLink(location.hash) || signInReturn(location.hash))) location.reload();
  else if (withdrawReturn(location.hash)) location.reload();
  // Read from the address the link went to (`newURL`), which this event carries.
  else if (REPORT && isReportLink(event.newURL ?? location.href)) {
    clearProtocolPayload(["report"]);
    for (const open of reportLinkListeners) open();
  }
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

// The round face at the start of a row of Contacts, as large as Activity's
// tip pictures: an icon (`path`) or the X mark (`x`). `className` names it
// for what it marks (`wallet-x-recipient-mark` on an X handle to tip).
function RowFace({ path = null, x = false, className = "" }) {
  return (
    <span aria-hidden="true" className={`grid size-[34px] shrink-0 place-items-center rounded-full border border-black dark:border-white ${className}`}>
      {x ? <XLogo className="size-[14px]" /> : <Icon path={path} className="size-[18px]" />}
    </span>
  );
}

// The label of Contacts' list (Your contacts), over its rows.
const CONTACTS_LABEL = "px-3.5 pb-1 pt-3 text-[12px] font-semibold";

const QR_ICON = "M200-400v-80h80v80h-80Zm-80-80v-80h80v80h-80Zm360-280v-80h80v80h-80ZM180-660h120v-120H180v120Zm-60 60v-240h240v240H120Zm60 420h120v-120H180v120Zm-60 60v-240h240v240H120Zm540-540h120v-120H660v120Zm-60 60v-240h240v240H600ZM360-400v-80h-80v-80h160v160h-80Zm40-200v-160h80v80h80v80H400Zm-190-90v-60h60v60h-60Zm0 480v-60h60v60h-60Zm480-480v-60h60v60h-60Zm-50 570v-120H520v-80h120v-120h80v120h120v80H720v120h-80Z";
const SHARE_ICON = "M240-80q-33 0-56.5-23.5T160-160v-400q0-33 23.5-56.5T240-640h120v80H240v400h480v-400H600v-80h120q33 0 56.5 23.5T800-560v400q0 33-23.5 56.5T720-80H240Zm200-240v-447l-64 64-56-57 160-160 160 160-56 57-64-64v447h-80Z";
const SCAN_ICON = "M80-680v-200h200v80H160v120H80Zm0 600v-200h80v120h120v80H80Zm600 0v-80h120v-120h80v200H680Zm120-600v-120H680v-80h200v200h-80ZM700-260h60v60h-60v-60Zm0-120h60v60h-60v-60Zm-60 60h60v60h-60v-60Zm-60 60h60v60h-60v-60Zm-60-60h60v60h-60v-60Zm120-120h60v60h-60v-60Zm-60 60h60v60h-60v-60Zm-60-60h60v60h-60v-60Zm240-320v240H520v-240h240ZM440-440v240H200v-240h240Zm0-320v240H200v-240h240Zm-60 500v-120H260v120h120Zm0-320v-120H260v120h120Zm320 0v-120H580v120h120Z";
const COPY_ICON = "M360-240q-33 0-56.5-23.5T280-320v-480q0-33 23.5-56.5T360-880h360q33 0 56.5 23.5T800-800v480q0 33-23.5 56.5T720-240H360Zm0-80h360v-480H360v480ZM200-80q-33 0-56.5-23.5T120-160v-560h80v560h440v80H200Zm160-240v-480 480Z";
const RESEND_ICON = "M480-160q-134 0-227-93t-93-227q0-134 93-227t227-93q69 0 132 28.5T720-690v-110h80v280H520v-80h168q-32-56-87.5-88T480-720q-100 0-170 70t-70 170q0 100 70 170t170 70q77 0 139-44t87-116h84q-28 106-114 173t-196 67Z";
const DELETE_ICON = "M280-120q-33 0-56.5-23.5T200-200v-520h-40v-80h200v-40h240v40h200v80h-40v520q0 33-23.5 56.5T680-120H280Zm400-600H280v520h400v-520ZM360-280h80v-360h-80v360Zm160 0h80v-360h-80v360ZM280-720v520-520Z";
const CLOCK_ICON = "m612-292 56-56-148-148v-184h-80v216l172 172ZM480-80q-83 0-156-31.5T197-197q-54-54-85.5-127T80-480q0-83 31.5-156T197-763q54-54 127-85.5T480-880q83 0 156 31.5T763-763q54 54 85.5 127T880-480q0 83-31.5 156T763-197q-54 54-127 85.5T480-80Zm0-400Zm0 320q133 0 226.5-93.5T800-480q0-133-93.5-226.5T480-800q-133 0-226.5 93.5T160-480q0 133 93.5 226.5T480-160Z";
const HOURGLASS_ICON = "M320-160h320v-120q0-66-47-113t-113-47q-66 0-113 47t-47 113v120Zm160-360q66 0 113-47t47-113v-120H320v120q0 66 47 113t113 47ZM160-80v-80h80v-120q0-61 28.5-114.5T348-480q-51-32-79.5-85.5T240-680v-120h-80v-80h640v80h-80v120q0 61-28.5 114.5T612-480q51 32 79.5 85.5T720-280v120h80v80H160Z";
const PASTE_ICON = "M200-120q-33 0-56.5-23.5T120-200v-560q0-33 23.5-56.5T200-840h167q11-35 43-57.5t70-22.5q40 0 71.5 22.5T594-840h166q33 0 56.5 23.5T840-760v560q0 33-23.5 56.5T760-120H200Zm0-80h560v-560h-80v120H280v-120h-80v560Zm280-560q17 0 28.5-11.5T520-800q0-17-11.5-28.5T480-840q-17 0-28.5 11.5T440-800q0 17 11.5 28.5T480-760Z";
const UPLOAD_ICON = "M440-320v-326L336-542l-56-58 200-200 200 200-56 58-104-104v326h-80ZM240-160q-33 0-56.5-23.5T160-240v-120h80v120h480v-120h80v120q0 33-23.5 56.5T720-160H240Z";
const CHECK_ICON = "M382-240 154-468l57-57 171 171 367-367 57 57-424 424Z";
const SEARCH_ICON = "M784-120 532-372q-30 24-69 38t-83 14q-109 0-184.5-75.5T120-580q0-109 75.5-184.5T380-840q109 0 184.5 75.5T640-580q0 44-14 83t-38 69l252 252-56 56ZM380-400q75 0 127.5-52.5T560-580q0-75-52.5-127.5T380-760q-75 0-127.5 52.5T200-580q0 75 52.5 127.5T380-400Z";
const LIST_ICON = "M120-240v-80h720v80H120Zm0-200v-80h720v80H120Zm0-200v-80h720v80H120Z";
const ADD_ICON = "M440-440H200v-80h240v-240h80v240h240v80H520v240h-80v-240Z";
const PERSON_ADD_ICON = "M720-400v-120H600v-80h120v-120h80v120h120v80H800v120h-80Zm-360-80q-66 0-113-47t-47-113q0-66 47-113t113-47q66 0 113 47t47 113q0 66-47 113t-113 47ZM40-160v-112q0-34 17.5-62.5T104-378q62-31 126-46.5T360-440q66 0 130 15.5T616-378q29 15 46.5 43.5T680-272v112H40Zm80-80h480v-32q0-11-5.5-20T580-306q-54-27-109-40.5T360-360q-56 0-111 13.5T140-306q-9 5-14.5 14t-5.5 20v32Zm240-320q33 0 56.5-23.5T440-640q0-33-23.5-56.5T360-720q-33 0-56.5 23.5T280-640q0 33 23.5 56.5T360-560Zm0-80Zm0 400Z";
const MESSAGE_ICON = "M80-80v-720q0-33 23.5-56.5T160-880h640q33 0 56.5 23.5T880-800v480q0 33-23.5 56.5T800-240H240L80-80Zm126-240h594v-480H160v525l46-45Zm-46 0v-480 480Z";
const COURIER_ICON = "M240-160q-50 0-85-35t-35-85H40v-440q0-33 23.5-56.5T120-800h560v160h120l120 160v200h-80q0 50-35 85t-85 35q-50 0-85-35t-35-85H360q0 50-35 85t-85 35Zm0-80q17 0 28.5-11.5T280-280q0-17-11.5-28.5T240-320q-17 0-28.5 11.5T200-280q0 17 11.5 28.5T240-240ZM120-360h32q17-18 39-29t49-11q27 0 49 11t39 29h272v-360H120v360Zm600 120q17 0 28.5-11.5T760-280q0-17-11.5-28.5T720-320q-17 0-28.5 11.5T680-280q0 17 11.5 28.5T720-240Zm-40-200h170l-90-120h-80v120ZM360-540Z";

// One arrow splitting into two: Send to multiple recipients.
const SPLIT_ICON = "M440-160v-304L240-664v104h-80v-240h240v80H296l224 224v336h-80Zm154-376-58-58 128-126H560v-80h240v240h-80v-104L594-536Z";
const CHEVRON_RIGHT_ICON = "M504-480 320-664l56-56 240 240-240 240-56-56 184-184Z";
const MONITOR_ICON = "M160-840h640q33 0 56.5 23.5T880-760v440q0 33-23.5 56.5T800-240H520v80h160v80H280v-80h160v-80H160q-33 0-56.5-23.5T80-320v-440q0-33 23.5-56.5T160-840Zm0 80v440h640v-440H160Z";
const SUN_ICON = "M480-690a210 210 0 1 1 0 420 210 210 0 1 1 0-420Zm0 75a135 135 0 1 0 0 270 135 135 0 1 0 0-270ZM440-900h80v120h-80zM440-180h80v120h-80zM60-520h120v80H60zM780-520h120v80H780zM155-750l55-55 90 90-55 55zM715-660l-55-55 90-90 55 55zM155-210l90-90 55 55-90 90zM715-300l90 90-55 55-90-90z";
const MOON_ICON = "M520-120q-150 0-255-105T160-480q0-135 89-236t219-121q-30 52-30 116 0 128 90 218t218 90q55 0 102-20-17 134-110 224t-218 89Zm0-80q83 0 148-41.5T769-340l-23 2q-159 0-272.5-113.5T360-724v-8q-59 39-89.5 106T240-480q0 116 82 198t198 82Z";
const EDIT_ICON = "M200-200h57l391-391-57-57-391 391v57Zm-80 80v-170l528-527q12-11 26.5-17t30.5-6q16 0 31 6t26 18l55 56q12 11 17.5 26t5.5 30q0 16-5.5 30.5T817-647L290-120H120Zm640-584-56-56 56 56Zm-141 85-28-29 57 57-29-28Z";
const REDEEM_ICON = "M160-280v80h640v-80H160Zm0-440h88q-5-9-6.5-19t-1.5-21q0-50 35-85t85-35q30 0 55.5 15.5T460-826l20 26 20-26q18-24 44-39t56-15q50 0 85 35t35 85q0 11-1.5 21t-6.5 19h88q33 0 56.5 23.5T880-640v440q0 33-23.5 56.5T800-120H160q-33 0-56.5-23.5T80-200v-440q0-33 23.5-56.5T160-720Zm0 320h640v-240H596l84 114-64 46-136-184-136 184-64-46 82-114H160v240Zm200-320q17 0 28.5-11.5T400-760q0-17-11.5-28.5T360-800q-17 0-28.5 11.5T320-760q0 17 11.5 28.5T360-720Zm240 0q17 0 28.5-11.5T640-760q0-17-11.5-28.5T600-800q-17 0-28.5 11.5T560-760q0 17 11.5 28.5T600-720Z";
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

// A small cache of rendered QR images by size and text. A card may still
// use an evicted image, so leave it to the garbage collector.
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
  const { canvas } = drawQr(text, size, document.createElement("canvas"));
  if (drawn(canvas)) return canvas;
  canvas.width = canvas.height = 0;
  return null;
}

// The QR image at the requested pixel size, or null if drawing failed.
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
    asked.set(id, ({ image }) => {
      asked.delete(id);
      resolve(image ?? drawOnPage(text, size));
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

// Show the complete QR as soon as drawing finishes. The shield remains
// visible while a new QR is drawing. When only the size changes, keep the
// current QR scaled until its replacement is ready. Release canvas memory
// when the image unmounts for Safari.
function QrImage({ text, size: side = QR_SIZE, className = "" }) {
  const ref = useRef(null);
  // The text of the QR the card shows, or null.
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
      return void ctx.drawImage(ready, 0, 0);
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
    renderQr(text, size).then((image) => {
      if (!live) return;
      showing.current = text;
      if (image) ctx.drawImage(image, 0, 0);
      else drawQr(text, size, canvas);
    });
    return () => { live = false; };
  }, [text, side]);
  return <canvas ref={ref} className={`block ${className}`} style={{ width: side, height: side, borderRadius: Math.round(side * 0.04) }} />;
}

// Every QR in the app is a QrTile: the code
// on a white tile with rounded corners and the same 12 px white margin on
// every side (`p-3`), the tile as large as the code, the code as large as the box it
// is put in allows (in steps of 4 px) and centred in it. The tile is a
// button that leans under the finger. It fills its box, so whoever places it
// sets its room, and shows nothing while the room is too small for a code.
const QR_MARGIN = 12;
// The smallest code drawn (`min`): 64 px for a short one, a gift's link. A
// payment request's code has about 79 modules a side with its quiet zone,
// drawn as dots around the shield, and under about 3 device pixels a module
// the wallet's own fallback scanner (jsQR) stops reading it reliably: on a
// 2x screen, read from the pixels drawn, it read every size from 116 px up
// and missed 104 and 112, so Request draws none smaller (`QR_MIN`).
const QR_MIN = 116;
function QrTile({ text, label, disabled, onClick, min = 64 }) {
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
      {size >= min && (
        <PressDepth depth={0} tilt={4} onClick={onClick} disabled={disabled} aria-label={label} className="h-auto! rounded-[10px]! border-0! bg-white! p-3! ring-1 ring-black/15 dark:bg-white! dark:ring-0">
          <QrImage text={text} size={size} />
        </PressDepth>
      )}
    </div>
  );
}

// The bottom inset uses part of the top padding so the code and its
// actions can sit higher without changing the room available to the code.
function QrPanel({ text, label, disabled, onClick, children, bottomInset = 0, keypad, min }) {
  return (
    <div className="wallet-qr-panel flex min-h-0 flex-1 flex-col" style={{ padding: `${keypad ? 4 : CARD_PAD - bottomInset}px ${CARD_PAD}px ${keypad ? 4 : bottomInset}px` }}>
      {keypad
        ? <div className="wallet-keypad-slot">{keypad}</div>
        : <QrTile text={text} label={label} disabled={disabled} onClick={onClick} min={min} />}
      <div className="flex shrink-0 items-center justify-center gap-3 whitespace-nowrap text-[12px]" style={{ height: CARD_PAD }}>
        {children}
      </div>
    </div>
  );
}

// One transfer's handoff, among its row's actions: the payment's coin proof,
// sealed to its payee, as a file. It exists only once the transfer's sigil is
// on-chain. Until then the action is greyed and a tap or hover says why. The
// sealed handoff is prepared when the row opens (the wallet proves it then).
// A press not answered within a moment (`PROOF_BUSY_MS`) shows: the action
// reads "Preparing…", greyed, until that press's hand-out has started or
// failed, whether it waits for the file or for the wallet turn that hands it
// out (`shareHandoff`, which queues behind the wallet's other turns). A press on a prepared file calls the
// share within the tap. A press while the file is being prepared is handed
// out once, when the file for that payment and wallet view arrives, and is
// dropped if preparation fails, the row closes, or the payment or wallet
// changes. The press stays shown until `shareHandoff` settles: once the
// download has started, or, on a phone or tablet, the share sheet has
// closed (and, for a payment this file delivers, `handOver`, the payment is
// marked delivered): a sheet being put up cannot be told apart from one that
// is open, and a press meanwhile would be refused a second sheet.
// Presses meanwhile do nothing, so one press never hands the file out twice.
// A hand-out that fails reads "Failed", as Copy link does, and can be pressed
// again; the user closing the share sheet is not a failure and shows nothing.
// The hand-out turn is not `urgent`: urgency (wallet-driver.js,
// wallet-lock.js) only lets a hidden tab's call take the lock and pass a call
// standing aside; it does not move a call ahead in a shown tab's line, and a
// file should not be handed out from a hidden tab. If the wallet cannot make
// a file, the action is greyed and says so. A payment with no courier
// reaches its payee through this action (`handOver`); a courier payment's
// file is the same proof its courier carries, and sharing it does not change
// how the payment is delivered.
// It is the wallet's whose history listed the row (`useWalletView`), and a
// handoff prepared under another view is not shared.
const PROOF_BUSY_MS = 150;
function ProofAction({ id, ready, handOver }) {
  const [failed, setFailed] = useState(null);
  // The press being served (`{ id, handOver, view, started }`), as state for
  // the label and in a ref that the preparation's result and a second press
  // read before the row is drawn again; and the press whose hand-out failed.
  const [busy, setBusy] = useState(null);
  const [error, setError] = useState(null);
  const tap = useRef(null);
  // The handoff the current preparation produced.
  const done = useRef(null);
  // Shown only once the press has waited `PROOF_BUSY_MS`: a hand-out that
  // starts sooner is its own answer, and a label swapped for a few
  // milliseconds only makes the row's actions jump.
  const [slow, setSlow] = useState(null);
  useEffect(() => {
    if (!busy) return setSlow(null);
    const timer = setTimeout(() => setSlow(busy), PROOF_BUSY_MS);
    return () => clearTimeout(timer);
  }, [busy]);
  const view = useWalletView();
  // The proof is prepared once per wallet the view names (`sameView`'s
  // three fields), whatever object carries them: an open row never proves
  // again because the screen was refreshed.
  const latest = useRef(view);
  latest.current = view;
  const { identity, instance, generation } = view ?? {};
  const matches = (h, at) => h?.id === id && h.handOver === handOver && sameView(h.view, at);
  const clear = (t) => {
    if (tap.current === t) {
      tap.current = null;
      setBusy(null);
    }
  };
  const hand = (t, h) => {
    t.started = true;
    wallet.shareHandoff(t.view, id, h).then(() => clear(t), () => {
      if (tap.current === t) {
        clear(t);
        setError(t);
      }
    });
  };
  useEffect(() => {
    tap.current = null;
    done.current = null;
    setBusy(null);
    setError(null);
    const at = latest.current;
    if (!ready || !at) return;
    let active = true;
    setFailed(null);
    wallet.prepareHandoff(at, id, { handOver }).then((prepared) => {
      if (!active) return;
      done.current = prepared;
      const t = tap.current;
      if (t && !t.started) {
        // Handed out after an await, outside the tap's user activation: a
        // browser may refuse the share sheet (`NotAllowedError`, Safari),
        // and `handOverHandoff` then saves the file instead.
        if (matches(t, at) && matches(prepared, latest.current)) hand(t, prepared);
        else clear(t);
      }
    }, () => {
      if (!active) return;
      tap.current = null;
      setBusy(null);
      setFailed({ id, view: at });
    });
    return () => {
      active = false;
      tap.current = null;
    };
  }, [ready, handOver, id, identity, instance, generation]);
  if (!ready) return <ProofNotReady />;
  const unavailable = failed?.id === id && sameView(failed.view, view);
  if (unavailable) {
    return <ProofNotReady name="Proof file unavailable" text={handOver ? "This wallet could not make this payment's proof file." : "This payment's proof reaches the payee through its courier, not as a file."} />;
  }
  const press = () => {
    // A second press before the row is drawn again does nothing.
    if (matches(tap.current, view)) return;
    const t = { id, handOver, view, started: false };
    tap.current = t;
    setBusy(t);
    setError(null);
    if (matches(done.current, view)) hand(t, done.current);
  };
  const pending = slow !== null && slow === busy && matches(busy, view);
  return (
    <ActivityAction
      icon={SHARE_ICON}
      label={pending ? "Preparing…" : matches(error, view) ? "Failed" : "Proof"}
      name={pending ? "Preparing proof" : "Share handoff"}
      onClick={press}
      disabled={pending}
    />
  );
}

function ProofNotReady({ name = "Proof not ready yet", text = "Proof comes once the sigil is on-chain." }) {
  const [open, setOpen] = useState(false);
  const hovered = useRef(false);
  const hover = (over) => (event) => {
    if (event.pointerType !== "mouse") return;
    hovered.current = over;
    setOpen(over);
  };
  return (
    <span className="inline-flex max-w-full opacity-40" onPointerEnter={hover(true)} onPointerLeave={hover(false)}>
      <Popover
        label="Proof not ready"
        open={open}
        onOpenChange={(next) => setOpen(next || hovered.current)}
        side="top"
        className="w-[200px] p-2.5! text-[12px] leading-snug"
        trigger={<ActivityAction icon={SHARE_ICON} label="Proof" name={name} />}
      >
        {text}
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
      // A placeholder file from an earlier build holds no coin: its payment
      // came through the courier.
      show(result.placeholder ? "Placeholder: no coin" : result.alreadyReceived ? "Already received" : result.received.length ? "Imported" : "Nothing new");
    } catch {
      show("Failed");
    }
  };
  return (
    <PressDepth depth={0} onClick={pick} wrapperClassName="w-full" className="h-auto! w-full flex-col! items-start! gap-0! border-0! px-3.5! py-3! text-left font-normal!">
      <span className="flex w-full items-center justify-between gap-2 text-[14px] font-medium">
        <span className="flex items-center gap-2">
          <Icon path={status === "Imported" ? CHECK_ICON : UPLOAD_ICON} className="size-[20px]" />
          Import a coin proof
        </span>
        <Swap id={status}>{status && <span className="text-[12px] font-normal">{status}</span>}</Swap>
      </span>
      <span className="w-full truncate text-[12px]">A payer can send you a coin proof as a file</span>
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

// Send and Add contact each start their scanner once per page load.
const scannersStartedOnEntry = new Set();

function Scanner({ entryPoint, close, onResult, onCancel, instruction, active = true }) {
  const video = useRef(null);
  const result = useRef(onResult);
  result.current = onResult;
  const visible = useIsPresent();
  const cardOpen = useContext(MyCardOpen);
  const present = active && visible && !cardOpen;
  const [attempt, setAttempt] = useState(() => scannersStartedOnEntry.has(entryPoint) ? null : "entry");
  const [error, setError] = useState("");
  const start = () => {
    setError("");
    setAttempt("tap");
  };

  useLayoutEffect(() => {
    if (!present) {
      // A scanner that stays mounted while hidden stops and waits for a tap
      // afterward, unless its entry point has yet to make its first request.
      if (attempt !== "entry" || scannersStartedOnEntry.has(entryPoint)) setAttempt(null);
      setError("");
      return;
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
      // Let any effect cleanup run before asking the browser for the camera.
      await Promise.resolve();
      if (stopped) return;
      if (attempt === "entry") {
        if (scannersStartedOnEntry.has(entryPoint)) return setAttempt(null);
        scannersStartedOnEntry.add(entryPoint);
      }
      try {
        stream = await navigator.mediaDevices.getUserMedia({ video: { facingMode: { ideal: "environment" } }, audio: false }).catch((failure) => {
          // An unavailable facing mode can be retried with any camera. A
          // permission decision or a scanner that closed must end the attempt.
          if (stopped || !["OverconstrainedError", "NotFoundError"].includes(failure?.name)) throw failure;
          return navigator.mediaDevices.getUserMedia({ video: true, audio: false });
        });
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
            // Once: the scanner stays mounted while it fades out.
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
        setAttempt(null);
        if (failure?.name === "NotAllowedError") {
          setError("Camera access was denied. Allow camera access in this site's browser settings, then try again.");
          return;
        }
        const message = "QR scanner not available";
        if (onCancel) onCancel(message);
        else setError(message);
      }
    })();
    return stop;
  }, [attempt, entryPoint, present]);

  return (
    <section aria-label="QR scanner" className={instruction ? "relative flex min-h-0 flex-1 flex-col gap-3 p-3" : "flex min-h-0 flex-1 flex-col items-center"}>
      {close && <div className="absolute right-1 top-1">{close}</div>}
      {/* The instruction sits right over the camera (or Click to scan),
          not at the top of the space the camera is centred in. */}
      <div className="flex min-h-0 w-full flex-1 flex-col items-center justify-center gap-3">
        {instruction && !error && <div className="shrink-0 px-8 text-center text-[14px]">{instruction}</div>}
        {error ? (
          <div className="flex max-w-72 flex-col items-center gap-2 text-center">
            <CardError message={error} />
            <div className="flex flex-wrap justify-center gap-2">
              <TextAction icon={SCAN_ICON} onClick={start}>Try again</TextAction>
              <TextAction icon={CLOSE_ICON} onClick={() => setError("")}>Dismiss</TextAction>
            </div>
          </div>
        ) : attempt ? (
          <video
            ref={video}
            autoPlay
            playsInline
            muted
            className="aspect-square min-h-0 max-h-full w-auto max-w-full rounded-[14px] bg-black object-contain" style={{ width: "min(100%, 280px)" }}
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

// Add a contact from its public card, scanned or pasted, under a name; or,
// with `introduction` (one that carries no request: those are Activity's),
// accept the one who introduced themselves under a name, or dismiss them.
// `startScanning`: open on Scan rather than Paste (Contacts' header icon).
// The name field is focused on Paste only: on Scan a phone's keyboard would
// cover the camera, so it is focused when the form turns to Paste, by a tap
// or by a scan that fills the card, and when it opens on Paste.
// With `onAddHandle` (networks with X tips), the field also takes an X
// handle (tips.js, `contactHandle`: `@handle`, an X profile link or a tip
// link, typed, pasted or scanned): the form then asks no name, looks the
// handle up on X (`names.profile`) and shows who it is, and Add saves it
// to the wallet's X contacts, unless X says there is no such account or it
// is among `savedHandles` already.
function AddContact({ contacts, introduction, initialCard = "", startScanning = false, nameField, onAdd, onAccept, onDismiss, onMessage, savedHandles = [], onAddHandle }) {
  const fieldId = useId();
  const [name, setName] = useState("");
  const [card, setCard] = useState(initialCard);
  const [nameError, setNameError] = useState("");
  const [cardError, setCardError] = useState("");
  const [busy, setBusy] = useState(false);
  const [scanning, setScanning] = useState(startScanning && !introduction && !initialCard);
  const xHandle = onAddHandle && !introduction ? contactHandle(card, location.href) : null;
  // The handle's X profile (`lookupProfile`), once looked up: `found`,
  // `missing` (no such account: not added) or `unavailable` (added all
  // the same, without a name).
  const [lookup, setLookup] = useState(null);
  // The handle being added here: saved by this form, it is not refused as
  // one saved already while the form leaves.
  const [adding, setAdding] = useState(null);
  const saved = !!xHandle && adding !== xHandle.handle && savedHandles.includes(xHandle.handle);
  useEffect(() => {
    if (!xHandle || saved) return;
    let live = true;
    Promise.resolve(NAMES?.profile?.(xHandle.handle)).catch(() => null)
      .then((found) => live && setLookup({ ...(found ?? { state: "unavailable" }), of: xHandle.handle }));
    return () => { live = false; };
  }, [xHandle?.handle, saved]);
  const profile = xHandle && lookup?.of === xHandle.handle ? lookup : null;
  const shownHandle = profile?.state === "found" ? profile.handle : xHandle?.shown;
  const handleError = !xHandle ? ""
    : saved ? `@${shownHandle} is already in your contacts`
    : profile?.state === "missing" ? noXAccount(xHandle.shown) : "";
  const take = (value) => {
    setCard(normalizeScannedPayment(value));
    setCardError("");
  };
  const chooseScanning = (next) => {
    flushSync(() => setScanning(next));
    if (!next) nameField?.current?.focus({ preventScroll: true });
  };
  // Opened on Paste outside a tap (a card's link, once the wallet is read),
  // `usePeople` cannot focus a field not yet drawn: the form does.
  useEffect(() => {
    if (!introduction && !scanning) nameField?.current?.focus({ preventScroll: true });
  }, []);
  // In the contacts card the refusals are the card's first row, not hints.
  // A handle's own refusal stands while the field holds it.
  const refusal = (xHandle ? cardError || handleError : nameError || cardError);
  useEffect(() => onMessage?.(refusal ? { key: refusal, text: refusal, error: true, onDismiss: refusal === handleError ? undefined : () => { setNameError(""); setCardError(""); } } : null), [refusal]);
  const save = async () => {
    if (scanning || busy) return;
    if (xHandle) {
      if (handleError || !profile) return;
      setBusy(true);
      setAdding(xHandle.handle);
      try {
        await onAddHandle({ handle: xHandle.handle, shown: shownHandle, name: profile.state === "found" ? profile.name : "" });
      } catch (e) {
        setAdding(null);
        setCardError(uiError(e, `Could not add @${shownHandle}`));
      } finally {
        setBusy(false);
      }
      return;
    }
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
      data-wallet-keyboard-pane={introduction ? undefined : ""}
      onSubmit={(event) => {
        event.preventDefault();
        save();
      }}
      className={`flex flex-col gap-1 ${introduction ? "" : "wallet-add-contact min-h-0 flex-1"}`}
    >
      {/* Scan and Paste as Activity's quiet tabs, at the top of the form a
          little way under the frame's title and ×; they stay put while the
          fields under them scroll. */}
      {!introduction && (
        <div className="shrink-0 pb-4 pt-3">
          <ActivityTabs
            label="Contact card input"
            options={[{ value: "scan", label: "Scan", disabled: busy }, { value: "paste", label: "Paste", disabled: busy }]}
            value={scanning ? "scan" : "paste"}
            onChange={(mode) => { setCardError(""); chooseScanning(mode === "scan"); }}
          />
        </div>
      )}
      <div data-wallet-keyboard-list={introduction ? undefined : ""}
        className={`no-scrollbar flex min-h-0 flex-col gap-1 ${scanning ? "flex-1" : "overflow-y-auto overscroll-y-contain [&>*]:shrink-0"}`}>
        {introduction && <p className="pb-1 text-[12px] leading-snug"><span className="tabular-nums">{shortAddress(introduction.mailbox)}</span> · Name them to accept.</p>}
        {/* Each field under a small caption of its own, so the name and
            the card do not read as one; Name keeps its caption over the
            camera on Scan, and goes with it for a handle. */}
        {!xHandle && <>
          <label htmlFor={`${fieldId}-name`} className={FIELD_CAPTION}>Name</label>
          <input
            ref={nameField}
            id={`${fieldId}-name`}
            aria-label="Name"
            value={name}
            onChange={(event) => {
              setName(event.target.value);
              setNameError("");
            }}
            maxLength={40}
            autoComplete="off"
            aria-invalid={!!nameError || undefined}
            className={`h-10 w-full rounded-[9px] border bg-transparent px-3 text-[14px] outline-none placeholder:text-black/40 focus-visible:ring-2 focus-visible:ring-black dark:placeholder:text-white/40 dark:focus-visible:ring-white ${nameError ? "border-red-500 dark:border-red-400" : "border-black dark:border-white"}`}
          />
          {!onMessage && nameError && <p className="text-[11.5px] leading-[16px] text-red-600 dark:text-red-400">{nameError}</p>}
        </>}
        {!introduction && (
          <>
            {scanning ? (
              <Scanner entryPoint="contact" instruction="Point the camera at a contact's QR" onResult={(value) => { take(value); chooseScanning(false); }} />
            ) : (
              <>
              <label htmlFor={`${fieldId}-card`} className={`${FIELD_CAPTION} ${xHandle ? "" : "pt-2"}`}>{onAddHandle ? "Contact card or X @handle" : "Contact card"}</label>
              <textarea
                id={`${fieldId}-card`}
                aria-label="Their contact card"
                placeholder="Paste here"
                value={card}
                onChange={(event) => take(event.target.value)}
                aria-invalid={!!cardError}
                autoCapitalize="off"
                autoComplete="off"
                spellCheck={false}
                rows={3}
                className="w-full resize-none rounded-[9px] border border-black bg-transparent p-3 text-[14px] dark:border-white"
              />
              </>
            )}
            {/* Who the handle is, as Contacts will list it. */}
            {!scanning && xHandle && !handleError && (
              <div role="group" aria-label={`X account @${shownHandle}`} className="flex items-center gap-3 px-1 py-2">
                <RowFace x className="wallet-x-recipient-mark" />
                <div className="min-w-0 flex-1">
                  <p className="truncate text-[14px] font-medium">@{shownHandle}</p>
                  <p className="truncate text-[12px]">{!profile ? "Looking up on X…" : profile.state === "found" && profile.name ? `${profile.name} · on X` : "on X"}</p>
                </div>
              </div>
            )}
          </>
        )}
      </div>
      {!scanning && <div className="flex shrink-0 flex-wrap justify-end gap-2 pt-1">
        {introduction && <PressDepth onClick={onDismiss} disabled={busy}>Dismiss</PressDepth>}
        <PressDepth type="submit" disabled={busy || (!introduction && !card.trim()) || (!!xHandle && (!profile || !!handleError))}>
          {introduction ? "Accept" : "Add"}
        </PressDepth>
      </div>}
    </form>
  );
}

// A contact: its name, the courier this wallet's cards for it name, the
// requests sent it, each to take back, and Remove contact, which a second tap
// confirms: the first says what becomes of the open requests sent to it,
// cancelled by the removal, or only forgotten where it cannot be sent a
// message (it is pending, or its card names no courier). The page goes
// back to the list once the wallet no longer has the contact. Why a removal
// of the contact failed is the host's (`removalError`, until
// `onDismissRemovalError` or the next removal), shown here while the page
// is, and on the list instead once it is not: kept above the page, it
// outlives a page that closes as it answers (a removal saved though its call
// failed, whose refresh drops the contact).
function ContactDetail({ contact, contacts, sent, courier, nameField, actions, removalError = null, onDismissRemovalError, onBack }) {
  const [name, setName] = useState(contact.name);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const [removing, setRemoving] = useState(false);
  const removalActions = useRef(null);
  useLayoutEffect(() => {
    if (!removing) return;
    const row = removalActions.current;
    const pane = row?.closest(".overflow-y-auto");
    if (!pane) return;
    // The warning adds height above the confirmation. Reveal both inside
    // the contact pane without scrolling the wallet or its navigation.
    const hidden = row.getBoundingClientRect().bottom - pane.getBoundingClientRect().bottom;
    if (hidden > 0) pane.scrollTop += Math.ceil(hidden);
  }, [removing, error, removalError]);
  // A contact the wallet no longer has leaves the page, whatever removed it:
  // its Remove contact (saved though the call failed), its row's, or another
  // tab. The page opens only from the contact's row, listed in `contacts`;
  // they are empty without being read only for another wallet shown than
  // the one they were read for, whose screen goes back to the list anyway.
  useEffect(() => {
    if (!contacts.some((c) => c.id === contact.id)) onBack();
  }, [contacts]);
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
  const open = sent.filter((r) => r.state === "open").length;
  const requests = `Your ${open === 1 ? "open request" : `${open} open requests`} to ${contact.name}`;
  const reachable = !contact.pending && !!contact.card_courier;
  // A removal's failure is not this page's own `error`: the host keeps it
  // (`removalError`), shown here or, once the page is gone, on the list.
  const remove = async () => {
    if (!removing) return setRemoving(true);
    setBusy(true);
    setError("");
    try {
      await actions.removeContact(contact.id);
      onBack();
    } catch {
      // Kept by the host.
    }
    setBusy(false);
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
          {contact.pending && <p className="text-[12px] leading-snug">They can be cancelled once they have accepted.</p>}
          {[...sent].reverse().map((r) => {
            const amount = r.amount ? formatBtc(r.amount) : "Any amount";
            const ended = r.state === "declined" || r.state === "cancelled";
            return (
              <div key={r.hash} className="flex items-center justify-between gap-2 text-[12px]">
                <span className={`min-w-0 truncate ${ended ? "opacity-70" : ""}`}>
                  <span className={ended ? "line-through" : ""}>{amount}</span>
                  {r.memo ? ` · ${r.memo}` : ""}
                  {r.state !== "open" && ` · ${r.state === "paid" ? "Paid" : r.state === "declined" ? "Declined" : "Cancelled"}`}
                </span>
                {r.state === "open" && !contact.pending && (
                  <PressDepth onClick={() => run(() => actions.cancelRequest(contact.id, r.hash), "Could not cancel the request")} disabled={busy} aria-label={`Cancel the request for ${amount}`} className="h-8! shrink-0 px-2! text-[12px]!">
                    Cancel
                  </PressDepth>
                )}
              </div>
            );
          })}
        </div>
      )}
      {error && <p role="alert" className="text-center text-[12px] leading-snug text-red-600 dark:text-red-400">{error}</p>}
      {removalError && (
        <div className="flex items-center gap-2">
          <p role="alert" className="min-w-0 flex-1 text-center text-[12px] leading-snug text-red-600 dark:text-red-400">{removalError.text}</p>
          {onDismissRemovalError && (
            <PressDepth depth={0} aria-label="Dismiss" onClick={onDismissRemovalError} className="h-8! w-8! shrink-0 border-0! px-0!">
              <Icon path={CLOSE_ICON} className="size-[12px]" />
            </PressDepth>
          )}
        </div>
      )}
      {removing && (
        <p role="status" className="text-[12px] leading-snug">
          {open > 0 && (reachable
            ? `${requests} will be cancelled. `
            : `${requests} cannot be cancelled${contact.pending ? " before they accept" : ""}: ${open === 1 ? "it is" : "they are"} forgotten, and could still be paid. `)}
          They are not told of the removal, and what they pay you still arrives, without their name.
        </p>
      )}
      <div ref={removalActions} className="flex items-center justify-between gap-2 pt-1">
        <TextAction icon={DELETE_ICON} onClick={remove} disabled={busy}>
          {removing ? "Tap again to remove" : "Remove contact"}
        </TextAction>
        <PressDepth onClick={rename} disabled={busy}>Save</PressDepth>
      </div>
    </div>
  );
}

function MyCardDialog({ actions, onClose }) {
  const [message, setMessage] = useState(null);
  const helpId = useId();
  return (
    <FullscreenCard label="My contact" descriptionId={helpId} onClose={onClose}>
      <h1 className="shrink-0 text-xl font-bold">My contact</h1>
      <p id={helpId} className="mt-2 max-w-[36ch] shrink-0 text-center text-sm leading-snug">
        Share this card so someone can add you and send or request payments.
      </p>
      <div className="wallet-my-contact-qr flex aspect-[10/11] min-h-[180px] max-h-[22rem] w-full flex-col">
        <MyCardView actions={actions} onMessage={setMessage} />
      </div>
      <p role={message?.error ? "alert" : "status"} className={`min-h-8 shrink-0 px-4 text-center text-[13px] ${message?.error ? "text-red-600 dark:text-red-400" : ""}`}>{message?.text}</p>
    </FullscreenCard>
  );
}

// Close the card with the close button, a tap outside its content or Escape.
function FullscreenCard({ label, descriptionId, onClose, children }) {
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
      aria-describedby={descriptionId}
      onClick={(event) => event.target === event.currentTarget && onClose()}
      className="fixed inset-0 z-50 flex flex-col items-center overflow-y-auto bg-white px-4 pb-[max(12px,env(safe-area-inset-bottom))] pt-[max(48px,calc(env(safe-area-inset-top)+36px))] dark:bg-black"
    >
      <div className="fixed right-4 top-[max(12px,env(safe-area-inset-top))]">
        <FlatClose label={`Close ${label.toLowerCase()}`} onClick={onClose} />
      </div>
      <div className="my-auto flex min-h-0 w-full max-w-[420px] flex-col items-center">{children}</div>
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

// The rails a withdrawal pays out on (their icons mark a destination typed
// on Send to), and the lines the page before a withdrawal's review shows
// for each: what it pays to, and whether a fee comes out of the amount (the
// bridge pays the script the coin's value less a size fee, while a
// Lightning payment's review shows the routing fee cap the payer approves,
// and what the route does not use comes back).
const BITCOIN_ICON = "M360-120v-80H240v-80h80v-400h-80v-80h120v-80h80v80h80v-80h80v85q52 14 86 56.5t34 98.5q0 29-10 55.5T682-497q35 21 56.5 57t21.5 80q0 66-47 113t-113 47v80h-80v-80h-80v80h-80Zm40-400h160q33 0 56.5-23.5T640-600q0-33-23.5-56.5T560-680H400v160Zm0 240h200q33 0 56.5-23.5T680-360q0-33-23.5-56.5T600-440H400v160Z";
const BOLT_ICON = "m320-80 40-280H160l360-520h80l-40 320h240L400-80h-80Z";
const RAILS = {
  bitcoin: { takes: "To a Bitcoin address", fee: "Network fee taken from the amount" },
  lightning: { takes: "To an invoice or name@domain", fee: "Routing fee shown before you pay" },
};
// How long a typed Lightning amount must stay unchanged before its routing
// fee is asked for. Each quote has the payout service look up the payee's
// terms, fetch a real invoice and ask LND for a route under a small shared
// pool of lookups; an aborted fetch does not stop that work, so a quote per
// keypress could crowd out the one for the amount finally typed.
const QUOTE_SETTLE_MS = 350;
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

// Send: the balance in the top section, and under it one card. Send opens
// on Send to: one field for a contact's name, an X handle, an address or a
// request, with Scan at its end, then a row of chips: Onboard someone new
// (Gift's page) and the recent payees that fit. Then the contacts and
// previously tipped X handles by name, and at the foot Send to
// multiple recipients. What is typed filters the contacts, or, where it
// is no contact's name, shows the one recipient Send reads in it. A
// recipient chosen opens its review, its amount typed on the number pad.
// Send to multiple recipients opens its own page (`many`): tabs for
// Contacts and Addresses, each collecting recipients as chips, and
// Continue with their number. Contacts lists saved contacts and, where the
// network has a batch tip service (`onTipList`), previously tipped X handles
// together by name. A new `@handle` can be typed and added.
// Continue opens the review of the list (`list`): every payee with its own
// amount box, typed into directly (no number pad), one Total, one switch to
// tell the contacts who paid, and one slide. The contacts and addresses
// are paid on one sigil; the handles go after them as one tip list. The
// frame's × steps back from the page to Send to, and from the review back
// to the page, their chips and amounts kept. A Bitcoin or Lightning destination is a withdrawal,
// made on its own, and a new one shows a page saying it leaves the
// private pool before its review. Scanning is for one recipient: the
// scanner can use the footer above the tab bar, for Enter payment
// request, the editor for one request or a list.
// Each opening starts afresh on Send to, or on what it was opened with; only
// a failure's Review payments gives back the payments a refused send left
// (`draft`, a ref the App keeps).
// Send's refusal once the wallet it was opened for is no longer the one open.
const SEND_WALLET_REPLACED = "This wallet was replaced: close Send and review the payment again";
// The code shares or copies the request. Older requests can carry a saved message.
// `cover` (the address book) takes the code's place; `ask` (Ask for a chosen
// contact) sits beside Copy link under it.
function QrCard({ uri: current, memo, message, heading, editor, pad, cover, ask, canShare, copied, onHandOut, onCopy }) {
  // A card fading out keeps the request it last rendered: no code to scan.
  const uri = useIsPresent() ? current : "";
  const box = useBox();
  return (
    <div data-request-card className={`flex min-h-0 flex-1 flex-col overflow-hidden ${box}`}>
      {heading}
      {message}
      {cover || (
        <QrPanel text={uri} label={canShare ? "Share the request" : "Copy the request"}
          disabled={!uri || !!editor} onClick={onHandOut} bottomInset={16} min={QR_MIN}
          keypad={pad}>
          {editor || (
            <>
              <TextAction icon={copied ? CHECK_ICON : COPY_ICON} onClick={onCopy} disabled={!uri}>
                {copied ? "Copied" : "Copy link"}
              </TextAction>
              {ask}
            </>
          )}
        </QrPanel>
      )}
      {memo && <p data-wallet-keyboard-secondary={cover ? "" : undefined}
        className="request-memo shrink-0 border-t border-black px-3 py-2 text-[13px] dark:border-white">{memo}</p>}
    </div>
  );
}

// The currency button is separate so tapping the value always edits it.
// `notice={false}`: the caller shows the pad's refusal itself, where the
// field sits in a list too short for it. A `sub` given keeps its line while
// empty (no price yet), so nothing under the field moves when it fills.
function AmountField({ amount, price, label = "Amount", compact = false, current = false, sub, onEdit, notice = true }) {
  const unit = amount.inUsd ? "$" : "₿";
  return (
    <div ref={amount.scope} className={compact ? "w-28 shrink-0 pr-2" : "mx-auto w-full max-w-72"}>
      <div className="flex items-center gap-2">
      <div className={`relative flex min-w-0 flex-1 items-center rounded-lg border px-2 ${amount.hit ? "border-red-600" : "border-current"}`}>
        {onEdit && <button type="button" aria-label={amount.sats ? "Edit amount" : "Add amount"} onClick={onEdit}
          className="absolute inset-0 rounded-lg" />}
        <span className="relative shrink-0 py-2">{unit}</span>
        {/* Typed on the wallet's own number pad, never the system keyboard. */}
        <output aria-label={label} data-current-amount={current || undefined} className={`min-w-0 flex-1 py-1 text-right tabular-nums ${compact ? "text-base" : "text-3xl"}`}>{amount.amountStr || "0"}</output>
      </div>
      {/* ₿ or $, the sliding toggle, beside a field of its own size; its
          room is kept, hidden, until there is a price to switch to. */}
      {!compact && <CurrencyToggle amount={amount} className={`shrink-0 ${price ? "" : "invisible"}`} />}
      </div>
      {amount.hit && notice ? <Notice>{amount.refusal}</Notice> : sub !== undefined && <div className="wallet-amount-sub mt-1 text-center text-xs">{sub || " "}</div>}
    </div>
  );
}

// The amount and action bar reserve their space. The keypad fits between them.
function AmountCard({ heading, close, confirmation, locked, actionsRef, children }) {
  return (
    <div className="flex min-h-0 flex-1 flex-col overflow-hidden">
      {close && <div className="flex shrink-0 justify-end px-1 pt-1">{close}</div>}
      <div inert={locked || undefined} className={`flex min-h-0 flex-1 flex-col px-3 ${close ? "" : "wallet-amount-top"}`}>
        {heading}
      </div>
      {(confirmation || children) && <div ref={actionsRef} className={`shrink-0 gap-2 px-1.5 py-1 ${confirmation ? "flex items-center" : "grid auto-cols-fr grid-flow-col"}`}>
        {confirmation || children}
      </div>}
    </div>
  );
}

function NumberPad({ amount, onChange = amount.enter }) {
  const ref = useRef(null);
  const press = key => {
    const value = amount.amountStr;
    if (key === "del") onChange(value.slice(0, -1));
    else if (key === ".") {
      if (amount.inUsd && !value.includes(".")) onChange((value || "0") + ".");
    } else onChange((value === "0" ? "" : value) + key);
  };
  useKeypadKeyboard(ref, press, amount.inUsd);
  return (
    <div ref={ref} role="group" aria-label="Number pad" className="mt-2 grid w-full grid-cols-3 gap-x-2 gap-y-1">
      {["1", "2", "3", "4", "5", "6", "7", "8", "9", ".", "0", "del"].map(key => (
        <PressDepth key={key} depth={1} aria-label={key === "del" ? "Delete" : key === "." ? "Decimal point" : key}
          disabled={key === "." && !amount.inUsd} onClick={() => press(key)} className="number-pad-key w-full">
          {key === "del" ? <Icon path={BACKSPACE_ICON} className="size-5" /> : key}
        </PressDepth>
      ))}
    </div>
  );
}

function SendOption({ icon, onClick, disabled, label, description, children }) {
  return (
    <PressDepth depth={0} aria-label={label} onClick={onClick} disabled={disabled}
      wrapperClassName="w-full rounded-none! border-b border-black/15 last:border-b-0 dark:border-white/20"
      className="h-auto! min-h-11 w-full justify-start! gap-3! rounded-none! border-0! px-2! py-2! text-left">
      <Icon path={icon} className="size-5 shrink-0" />
      <span className="min-w-0 flex-1">
        <span className="block font-semibold">{children}</span>
        {description && <span className="block text-xs font-normal">{description}</span>}
      </span>
      <Icon path={CHEVRON_RIGHT_ICON} className="size-5 shrink-0" />
    </PressDepth>
  );
}

// What a withdrawal on each rail shows outside the private pool.
const PRIVACY = {
  bitcoin: "Bitcoin withdrawals make the payout amount and destination publicly visible on-chain.",
  lightning: "For Lightning, the payout service can see the amount and destination.",
};

function WithdrawalPrivacy({ rail }) {
  return (
    <p className="shrink-0 px-2 py-2 text-xs leading-snug">
      <strong>You’re leaving the private pool.</strong> {PRIVACY[rail]}
    </p>
  );
}

// Request's address book: a filter over the rows (`children`, given it).
function InlineContactPicker({ children }) {
  const [query, setQuery] = useState("");
  return (
    <div data-wallet-keyboard-pane className="wallet-contact-picker my-2 flex min-h-0 w-full flex-col overflow-hidden">
      <div className="flex shrink-0 items-center gap-2 border-b border-current px-2">
        <input type="text" aria-label="Find a contact" placeholder="Find a contact" autoComplete="off" enterKeyHint="done"
          value={query} onChange={event => setQuery(event.target.value)}
          onKeyDown={event => {
            if (event.key === "Enter" && !event.nativeEvent.isComposing) {
              event.preventDefault();
              event.currentTarget.blur();
            }
          }}
          className="h-8 min-w-0 flex-1 bg-transparent text-[13px]" />
      </div>
      {children(query.trim().toLowerCase())}
    </div>
  );
}

function formatDollarInput(value) {
  if (!value) return "$0.00";
  const [whole, fraction] = value.split(".");
  return "$" + Number(whole).toLocaleString("en-US") + (fraction === undefined ? "" : "." + fraction);
}

function dollarEntryFromSats(sats, price) {
  if (!sats || !price) return "";
  return String(Math.round(sats * price / 1e6) / 100);
}

const MAX_USD_WHOLE_DIGITS = 7;
const SEND_AMOUNT_REQUIRED = "Choose an amount";

// Whom this wallet paid most recently, newest first, each once:
// `{ handle }` (lower case) for a tip, by the handle its
// transfer was marked with (`tx.tip`), and `{ contact }` (a contact's id)
// for a payment the wallet records as made to a contact (`contactOf`, the
// App's `contactOfTransfer`). Read from the sent transfers alone; other
// payments (to an address, a gift link's funding) name nobody here.
function recentPayees(transfers, contactOf) {
  const sent = (Array.isArray(transfers) ? transfers : []).filter((tx) => tx?.direction === "OUTGOING");
  // Newest first; a transfer with no time yet (still being made) first of all.
  const newest = sent.map((tx, i) => ({ tx, i })).sort((a, b) => {
    const x = a.tx.created ?? "￿", y = b.tx.created ?? "￿";
    return x === y ? a.i - b.i : x < y ? 1 : -1;
  });
  const seen = new Set();
  const recents = [];
  for (const { tx } of newest) {
    const handle = typeof tx.tip?.handle === "string" ? tx.tip.handle.toLowerCase() : null;
    const contact = handle ? null : contactOf(tx)?.id;
    const key = handle ? `x:${handle}` : contact != null ? `c:${contact}` : null;
    if (!key || seen.has(key)) continue;
    seen.add(key);
    recents.push(handle ? { handle } : { contact });
  }
  return recents;
}

// A round chip of Send to's row: a 34px circle over a short label on one
// line; `name`, what it does in full. The circle holds `face` (a letter or
// an icon), or is `avatar`, a TipAvatar of that size.
const CHIP_SIZE = 34;
const CHIP_WIDTH = 54;
const CHIP_GAP = 4;
function SendChip({ face, avatar, label, name, onClick, disabled }) {
  return (
    <PressDepth depth={0} aria-label={name} onClick={onClick} disabled={disabled}
      wrapperClassName="w-(--send-chip-width) max-w-full shrink-0"
      className="h-auto! w-full flex-col! gap-1! rounded-lg! border-0! px-0! py-1! font-normal!">
      {avatar ?? <span className="grid size-[34px] shrink-0 place-items-center rounded-full border border-black text-[15px] font-semibold dark:border-white">{face}</span>}
      <span className="block w-full truncate text-center text-[11px] leading-tight">{label}</span>
    </PressDepth>
  );
}

// Measure the strip itself as the wallet pane changes size. Only mount
// shortcuts that fit, so Tab moves from the last visible chip to the list.
function SendShortcuts({ rowRef, recents, contacts, profiles, onOnboard, onPick, reading, replaced }) {
  const [slots, setSlots] = useState(1);
  useLayoutEffect(() => {
    const row = rowRef.current;
    const fit = (width) => {
      const next = Math.max(1, Math.floor((width + CHIP_GAP) / (CHIP_WIDTH + CHIP_GAP)));
      // Keep focus in the group if a resize removes its focused shortcut.
      if ([...row.children].slice(next).includes(row.ownerDocument.activeElement)) {
        row.firstElementChild.focus({ preventScroll: true });
      }
      setSlots(next);
    };
    fit(row.getBoundingClientRect().width);
    const watch = new ResizeObserver(([entry]) => fit(entry.contentRect.width));
    watch.observe(row);
    return () => watch.disconnect();
  }, [rowRef]);

  const chips = [];
  for (const r of recents) {
    if (chips.length >= slots - 1) break;
    if (r.handle) {
      if (!NAMES) continue;
      const key = r.handle.toLowerCase();
      const saved = savedProfile(profiles, key);
      const shown = saved?.handle ?? r.handle;
      chips.push(
        <SendChip key={`x:${key}`} name={`Tip @${shown} on X`} label={`@${shown}`}
          onClick={() => onPick(`@${key}`)} disabled={reading || replaced}
          avatar={<TipAvatar src={saved?.picture && NAMES.pictureUrl ? NAMES.pictureUrl(key) : null} size={CHIP_SIZE} />} />
      );
    } else {
      const contact = contacts.find((entry) => entry.id === r.contact);
      if (!contact) continue;
      // The whole name, cut short with an ellipsis where the chip is too
      // narrow: a first word alone can name two contacts alike ("Wallet A",
      // "Wallet B").
      const label = contact.name.trim();
      chips.push(
        <SendChip key={`c:${contact.id}`} name={`Pay ${contact.name}`} label={label} face={Array.from(label)[0]?.toUpperCase()}
          onClick={() => onPick(contact.card)} disabled={reading || replaced} />
      );
    }
  }

  return (
    <div className="shrink-0 border-b border-black px-2 py-1.5 dark:border-white">
      <div ref={rowRef} role="group" aria-label="Onboard and recent recipients" className="flex"
        style={{ "--send-chip-width": `${CHIP_WIDTH}px`, gap: CHIP_GAP }}>
        <SendChip name="Onboard someone new" label="Onboard" face={<Icon path={ADD_ICON} className="size-5" />}
          onClick={onOnboard} disabled={replaced} />
        {chips}
      </div>
    </div>
  );
}

function SendFlow({ inActivity = false, closeRef, start, draft, balance, price, header, onFull, foot, onFoot, book, nameAtMailbox, actions, faucet, onSend, onGift, gifts = [], onTakeBackGift, onGiftLink, onDone, onUnlocked, onPrefilled, onTipList, tipped = [], profiles = {}, recents = [], xContacts: savedX = starterXContacts(), xRemoved = [] }) {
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
  // The payments a refused send left (`draft`), given back only to a Send
  // opened to review them again (`start.draft`, a failure's Review
  // payments); any other opening starts afresh on Send to.
  const [restored] = useState(() => (start.draft && !start.address && !start.unlock && draft?.current) || null);
  // One given back from the review of one payment, which reopens on its pad.
  const padRestored = restored && !restored.many ? restored : null;
  useEffect(() => {
    if (replaced) setSendError(SEND_WALLET_REPLACED);
  }, [replaced]);
  // Opened on an X handle (a tip link, or a tip's Check again): Onboard's
  // page, with Gift's row on Tip on X and the handle checked as Send
  // opens.
  const [startTip] = useState(() => (NAMES && !start.unlock && start.address ? handleFromInput(start.address) ?? tipFromLink(start.address, location.href) : null));
  // Send to (`to`: the field, the chips and the contacts), Send
  // to multiple recipients (`many`), the review of one payment (`pad`),
  // the review of a list (`list`), the page before a withdrawal's review
  // (`leaving`), the scanner, Onboard's page (`amount`: the keypad with
  // Gift's row), the funded gift link, or withdrawal unlock. A draft given
  // back from a list's review (`many`) opens that review again.
  const [mode, setMode] = useState(() => start.unlock ? "unlock" : startTip ? "amount"
    : restored?.many ? "list"
    : start.address || padRestored?.list[padRestored.at].address ? "pad" : "to");
  // The amount a payee read next starts with: a restored draft's for the
  // payment it was being chosen for, else none.
  const entryAmount = useRef(padRestored?.list[padRestored.at].amount ?? 0);
  const scanFrom = useRef("to");
  const scanVisit = useRef(0);
  // The withdrawal waiting on the post step, as an attempt of its own
  // (each slide that opens the step makes a new one): claimed,
  // synchronously, by the first check of that attempt to answer, and
  // dropped by any navigation or by Send leaving, so no later answer, and
  // no answer from an earlier attempt, can send it.
  const awaitingPost = useRef(start.unlock ? {} : null);
  const move = (next) => setMode(next);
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
      // Reopening while the last pane is animating out mounts a new scanner
      // and starts its camera attempt.
      scanVisit.current += 1;
    }
    setSendError("");
    move(next);
  };
  // What the bridge pays, with this wallet's identity as `owner`, once a
  // Bitcoin address is on the pad; null until it answers.
  const [bridge, setBridge] = useState(null);
  // What the Lightning payout service pays, with `owner` likewise, once a
  // Lightning destination is on the pad; null until it answers.
  const [payout, setPayout] = useState(null);
  // The returned link belongs to the amount its funding slide confirmed.
  const [gift, setGift] = useState(null);
  // Gift's row on Onboard's page: `{ amount }`, the amount its funding
  // slide is for, renewed with every amount typed, so a slide begun on an
  // earlier amount cannot fund it.
  const [giftReview, setGiftReview] = useState(() => (startTip ? { amount: 0 } : null));
  const activeGiftReview = useRef(giftReview);
  const giftFunding = giftReview?.funding === true;
  const giftActions = useRef(null);
  const onboardRow = useRef(null);
  const giftShown = useRef(giftReview);
  const restoreGiftFocus = useRef(false);
  // An X handle entered in Send opens the tip review on the same keypad.
  const [giftKind, setGiftKind] = useState(startTip ? "tip" : "link");
  const [tipTyped, setTipTyped] = useState(startTip ?? "");
  const [tipTo, setTipTo] = useState(null);
  const [tipError, setTipError] = useState("");
  // The read a tip waits on (`readTipForReview`, its number in `reads`): while
  // it runs the keypad is locked (`tipLocked`).
  const [tipEntry, setTipEntry] = useState(null);
  const tipField = useRef(null);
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
    // Only as the row opens: an amount typed renews the review, and the
    // keypad keeps the focus it has.
    const opening = !!giftReview && !giftShown.current;
    giftShown.current = giftReview;
    if (giftReview && !giftFunding) {
      if (opening && giftKind !== "tip") giftActions.current?.querySelector("button")?.focus({ preventScroll: true });
    } else if (restoreGiftFocus.current) {
      restoreGiftFocus.current = false;
      // Back on Onboard someone new, the chips' first.
      onboardRow.current?.querySelector("button")?.focus({ preventScroll: true });
    }
  }, [giftReview, giftFunding]);
  const given = gift && gifts.find(entry => giftUrl(entry.secret) === gift.link);
  const [address, setPadText] = useState(startTip ? "" : start.address || padRestored?.list[padRestored.at].address || "");
  // The request on the pad as last put there, which an answer the wallet
  // gives later must be for (`decide`): kept as it is set, not as rendered.
  const padText = useRef(address);
  const setAddress = (text) => {
    padText.current = text;
    setPadText(text);
  };
  // The payee read, with the wallet's decisions of whom it goes to and can
  // tell (`payee`, `attribution`) once it answers; `tell` tells that contact
  // the payment was this wallet's (off by default where there is one: null
  // until set, which reads as off).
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
  // warning shows (`{ address, warn }`, `warn` whether its read would show
  // the page before a withdrawal's review): the user takes a new one or
  // asks for it all the same.
  const [reused, setReused] = useState(null);
  // A withdrawal's destination whose bridge could not be asked: `{
  // address, reuse }`, read again by Try again with the amount kept.
  const [bridgeRetry, setBridgeRetry] = useState(null);
  // Whether the withdrawal on the review was shown the page saying it
  // leaves the private pool: its review then does not say so again, and
  // one that skipped the page (a Retry, a kept draft) says it in a line.
  const [warned, setWarned] = useState(false);
  // Unset (null, which reads as off) until the switch is turned or a kept
  // payment restores it.
  const [tell, setTell] = useState(() => padRestored?.list[padRestored.at].tell ?? start.tell ?? null);
  // Whether this payment carries this wallet's card, for a payee that is
  // no accepted contact; null until switched, which is the setting below.
  const [attach, setAttach] = useState(() => padRestored?.list[padRestored.at].attach ?? start.attach ?? null);
  // The review shows the wallet's current default for attaching a card.
  // A change elsewhere applies when the next review opens.
  const [shareCard, setShareCard] = useState(null);
  useEffect(() => {
    if (mode !== "pad" && mode !== "list") return;
    let live = true;
    Promise.resolve(actions.shareCard()).then((on) => { if (live) setShareCard(!!on); }, () => {});
    return () => { live = false; };
  }, [mode]);
  // A handle whose wallet changed since this wallet kept its address: Tip
  // on X offers to pay the new one, once the user has checked.
  // `{ handle, view }`: the forget is made only for the wallet that read it
  // (`view`, as a checked tip's `tipView` below).
  const [keyChanged, setKeyChanged] = useState(null);
  const contacts = book.contacts;
  const typedField = useRef(null);
  // A request or list entered manually, or a pasted list being corrected.
  const [typing, setTyping] = useState(false);
  const [typed, setTyped] = useState("");
  // Null means the editor is accepting either a single request or a list.
  const [listErrors, setListErrors] = useState(null);
  const attempt = useRef(null);
  const reads = useRef(0);
  // The read that may still land as a list. A list is built from the draft
  // as it stood when its read began, so removing a payment abandons it.
  const listRead = useRef(null);
  const [reading, setReading] = useState(false);
  // A cancelled read ends `reading` at once (`cancelRead`), so the keypad
  // is given back then, not when the cancelled read's answer comes.
  const tipLocked = tipEntry !== null && reading;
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
  // from Activity. On the review of one payment (`pad`) there is one, at
  // `at`, its entry updated from the pad. On the review of a list
  // (`list`) there are as many as were listed, each with the amount typed
  // in its own box, and the pad holds none of them. One listed already
  // read, its payee and amount in place, is `pasted` (an address or
  // request listed: nobody told) or `chosen` (a contact chosen on Send to
  // multiple recipients, its chip's key: told where the review's switch
  // says); either is `listedRead`.
  const ids = useRef(restored ? Math.max(0, ...restored.list.map((p) => p.id)) + 1 : 1);
  const fresh = () => ({ id: ids.current++, intent: {}, address: "", amount: 0, recipient: null, kept: false });
  // `slid`: the intent (payment-intent.js) a payment's last slide confirmed,
  // or the one a refused or queued payment opened Send with, which a slide
  // with nothing changed confirms again; `requireUnpaid`, a request paid
  // from its Activity row, which the wallet must still find open.
  const [payments, setPayments] = useState(() => restored?.list ?? [{ ...fresh(), queued: start.queued, slid: reviewed, requireUnpaid: start.requireUnpaid === true, listed: start.listed ?? null }]);
  const [at, setAt] = useState(restored?.many ? 0 : restored?.at ?? 0);
  const listedRead = (p) => !!(p.pasted || p.chosen);
  // The X handles on the review of a list, tipped after its payments as one
  // tip list: `[{ handle, route, address, name, amount }]`, each route as
  // the tip service read it when Continue was pressed (the route the user
  // confirms), each amount typed in its own box. With them, the wallet's
  // room for them as read then (`tipLimits`: `{ balance, escrows }`).
  const [tips, setTips] = useState(() => restored?.tips ?? []);
  const [tipLimits, setTipLimits] = useState(() => restored?.tipLimits ?? null);
  // The review of a list's one switch, Tell recipients it was me (off
  // until turned on), for every contact there that can be told, and its
  // one Attach my contact card, for every payee that can take a card
  // (null until turned: the setting, `shareCard`).
  const [manyTell, setManyTell] = useState(() => restored?.manyTell === true);
  const [manyAttach, setManyAttach] = useState(() => restored?.manyAttach ?? null);
  // The review of a list's amounts as typed in whole sats. A box the
  // user has not edited shows its row's amount.
  const [typedAmounts, setTypedAmounts] = useState({});
  // Kept payments restored undecided are decided as Send opens: a batch
  // waits on every payee's decision.
  useEffect(() => {
    payments.forEach((p, i) => {
      if ((restored?.many || i !== at) && undecided(p.recipient)) decide(p.address, p.recipient, { id: p.id, tell: !p.pasted });
    });
  }, []);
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

  const exceeds = (value) => balance !== null && value > balance;
  // A request that names its amount fixes the pad.
  const amount = useAmount({ price, initial: start.amount, limit: exceeds, fixed: requested !== null,
    refusal: balance !== null ? `Only ${formatBtc(balance)} available` : undefined });
  const { sats, shake } = amount;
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
    // A total under the minimum leaves the recipient less than it after
    // any routing fee: it is refused here, with no quote asked.
    const short = requested == null ? lightningTotalRefusal(payout, recipient.lightning, sats, formatBtc) : "";
    if (short) {
      setFeeAnswer({ to: quoteTo, sats, payout, error: short, final: true, quoteAttempt });
      return;
    }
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
  }, [quotePayee, quoteTo, sats, payout, quoteAttempt, requested]);
  const quote = quoteTo && feeAnswer?.to === quoteTo && feeAnswer.sats === sats && feeAnswer.payout === payout && feeAnswer.quoteAttempt === quoteAttempt ? feeAnswer : null;
  const feeCap = quote?.cap;
  const recipientSats = requested == null ? sats - feeCap : sats;
  const maxDebit = recipientSats + feeCap;

  // A terminal read failure gives recipient selection back its controls.
  // The payee keeps its address and amount, since the same read may succeed
  // next time (a bridge that could not be reached).
  const failRead = (message, read) => {
    if (read !== reads.current) return false;
    setReading(false);
    setRecipient(null);
    setRequested(null);
    setStatus("");
    setSendError("");
    setRecipientError(message);
    move("to");
    return false;
  };

  // Whom a payment of the request `text` (parsed as `parsed`) goes to and
  // can tell, as the wallet decides (`actions.recipient`: `{ payee,
  // attribution }`, read in one wallet turn), put on its recipient once the
  // wallet answers, which may be after the pad shows it: the payment is
  // named for `payee` (`label`), and the Tell switch names `attribution`, so
  // the two never name different contacts. Until it answers the pad offers
  // neither switch and no slide (`deciding`): a late answer could otherwise
  // put a Tell switch in place of an Attach the user turned off, or change
  // what the slide confirms.
  // One that fails decides nobody: the payment goes anonymously. An answer is for the exact
  // request asked about: the pad takes it while `read` is still its read and
  // it still holds that request, a listed payment (`id`) while it still
  // holds that request, and never one at the same address alone, which
  // anyone can pair with a mailbox of their own. The answer for the request
  // held replaces any earlier one. `tell` says only whether the attribution,
  // and so the Tell switch, is offered (false for a pasted payment: no
  // switch); the switch is off by default either way.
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
  // A Bitcoin address or Lightning destination is a withdrawal: read as a
  // new destination (`warn`, by default one not kept from before), it
  // first shows the page saying the payment leaves the private pool
  // (`leaving`), whose Continue opens its review; one Send reopens (a
  // kept payment, a Retry) goes to the review at once. A destination of a
  // rail this network does not pay out to is refused, by name, where it
  // pays out to the other.
  const resolve = async (value, { preserve = false, reuse = false, scanned = false, read = ++reads.current, within = null, warn = !preserve } = {}) => {
    setReused(null);
    setBridgeRetry(null);
    setReading(true);
    setRecipientError("");
    setKeyChanged(null);
    setRequested(null);
    setStatus("");
    setSendError("");
    if (!preserve) {
      if (amount.sats !== entryAmount.current) amount.set(entryAmount.current, true);
      setPayments((list) => list.map((p, i) => i === at ? { ...p, intent: {}, queued: undefined, slid: null, requireUnpaid: false, listed: null, kept: false, pasted: false, chosen: false, shown: null } : p));
    }
    const fail = (message) => failRead(message, read);
    // A gift link is swept into this wallet, as when it is opened: taken
    // back, where this wallet made the gift.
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
    const handle = NAMES ? handleFromInput(value) ?? tipFromLink(value, location.href) : null;
    if (handle) {
      setAddress("");
      setRecipient(null);
      if (amount.inUsd) amount.set(preserve ? sats : entryAmount.current);
      // Shown as the user or the tip link wrote it, or else as the list
      // shows it (a saved profile's or a saved X contact's casing): `handle` is
      // lowercased for the lookup, and the field is read the same way
      // whatever its case.
      const written = tipLinkHandle(value, location.href) ?? String(value ?? "").trim().replace(/^@/, "");
      showTip(written !== handle && written.toLowerCase() === handle ? written : displayHandle(handle));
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
        const route = { tip: found.handle, registered: found.registered, exhausted: !found.registered && found.exhausted === true, tipAddress: found.address ?? null, tipAccount: found.registered && !found.address ? { user_id: found.user_id, key: found.key } : null, tipView: view, profile };
        // X's own case where it says more than the lowercased handle; an
        // all-lowercase answer keeps the case the field shows (the user's,
        // a saved X contact's).
        if (profile.state === "found" && profile.handle !== handle) setTipTyped(profile.handle);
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
    if (!normalized) return fail("Enter a payment request");
    // BOLT11 invoices and Lightning addresses are paid through the payout
    // service, as an ordinary payment to its standing request. An address is resolved
    // to what its service takes now; the Lightning payout service asks it for a fresh
    // invoice of the amount on every attempt.
    const named = wallet.lightning.available ? lightningAddress(normalized) : null;
    if (!wallet.lightning.available && wallet.withdrawals.available && (lightningAddress(normalized) || BOLT11_FORM.test(normalized))) {
      return fail("This network does not pay out over Lightning");
    }
    if (named || (wallet.lightning.available && isLightningInvoice(normalized))) {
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
      setWarned(warn);
      move(warn ? "leaving" : "pad");
      wallet.lightning.terms(sendView).then(
        async (terms) => {
          if (read !== reads.current) return;
          // Outside the withdrawal window the coin would only come back.
          const shut = withdrawalWindowNotice(terms);
          if (shut) return fail(shut);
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
          // A service that takes withdrawal tokens takes the bridge's: its
          // gate is read, and the kept tokens settled, as for a Bitcoin
          // address.
          let gated = null;
          if (terms.token_required) {
            try {
              gated = await wallet.withdrawals.status(sendView);
              if (read !== reads.current) return;
              if (gated.gate) await settleWithdrawalTokens(gated.view, gated.gate).catch(() => {});
            } catch (e) {
              if (read === reads.current) fail(uiError(e, "The bridge cannot be reached"));
              return;
            }
            if (read !== reads.current) return;
            if (!gated.gate) return fail("Lightning withdrawals need a token this network's bridge does not give");
          }
          // The payment is asked of the wallet that answered, under the
          // view it answered with, and refused if another has been
          // installed since.
          setPayout(gated ? { ...terms, bridge: gated } : terms);
        },
        (e) => {
          if (read !== reads.current) return;
          fail(uiError(e, "Lightning cannot be reached"));
        },
      );
      return true;
    }
    // Bitcoin addresses withdraw through the bridge.
    const onchain = (wallet.withdrawals.available || wallet.lightning.available) && (await wallet.withdrawals.isAddress(normalized).catch(() => false));
    if (read !== reads.current) return;
    if (onchain && !wallet.withdrawals.available) return fail("This network does not pay out to Bitcoin addresses");
    if (onchain) {
      // A Bitcoin address already withdrawn to stops here with a warning,
      // before an amount is entered: the wallet refuses it at the slide
      // unless the user asked for it (`reuse`, from Use anyway).
      const used = await wallet.withdrawals.addressUsed(sendView, normalized).catch(() => false);
      if (read !== reads.current) return;
      if (used && !reuse) {
        setReused({ address: normalized, warn });
        return fail(ADDRESS_USED_WARNING);
      }
      setRecipient({ withdraw: normalized, lightning: null, ...(used ? { reuse: true } : {}) });
      setConfirmation((value) => value + 1);
      setStatus("");
      setBridge(null);
      setPayout(null);
      setReading(false);
      setWarned(warn);
      move(warn ? "leaving" : "pad");
      wallet.withdrawals.status(sendView).then(
        async (status) => {
          if (read !== reads.current) return;
          // Outside the withdrawal window the bridge takes no new coin.
          const shut = withdrawalWindowNotice(status);
          if (shut) return fail(shut);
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
          setBridgeRetry({ address: normalized, reuse: used });
        },
      );
      return true;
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
    // A destination Send is opened with shows the page before a
    // withdrawal's review, unless it is one being tried again.
    if (start.address) resolve(start.address, { preserve: true, warn: !start.retried });
    else if (padRestored) show(padRestored.at, padRestored.list);
    // Opened to unlock a waiting withdrawal: the post step at once, for the
    // wallet that answers.
    if (start.unlock) {
      loadUnlock();
    }
  }, []);

  // The contacts card's Contact list (`ContactRows`) closes the request
  // editor it covers. Send opens no contact form: contacts are added on
  // the Contacts tab.
  const closeTyped = () => {
    cancelRead();
    setTyping(false);
  };
  useEffect(() => {
    if (mode !== "to") {
      setTyping(false);
      setQuery("");
    }
  }, [mode]);

  // Filter contacts, the wallet's saved X contacts (`savedX`) and past tip
  // recipients together, leaving out the handles removed from the saved X
  // contacts (`xRemoved`): one typed as @handle is still read.
  // Unrecognized text can still be a destination. Only choosing a row or
  // pressing Enter asks the wallet to resolve it.
  const [query, setQuery] = useState("");
  const [typedRecipient, setTypedRecipient] = useState(null);
  const filter = query.trim().toLowerCase();
  const contactMatches = contacts.filter((c) => c.name.toLowerCase().includes(filter));
  const recentHandles = NAMES ? recents.filter((r) => r.handle).map((r) => r.handle.toLowerCase()) : [];
  const knownHandles = NAMES
    ? [...new Set([
      ...savedX.map(({ handle }) => handle),
      ...[...tipped, ...recentHandles].map((handle) => handleFromInput(`@${handle}`)).filter((handle) => handle && !xRemoved.includes(handle)),
    ])]
    : [];
  // A saved profile's case, a saved X contact's, else the handle: a saved
  // all-lowercase handle (a registered route's, as the tip service names
  // it) says nothing of its case, so a contact's case wins over it.
  const displayHandle = (handle) => {
    const saved = savedProfile(profiles, handle)?.handle;
    return (saved !== handle && saved)
      || savedX.find((contact) => contact.handle === handle)?.shown
      || saved || handle;
  };
  const handleMatches = knownHandles.filter((handle) => handle.includes(filter.replace(/^@/, "")));
  const typedHandle = NAMES ? handleFromInput(query) : null;
  const hasMatches = contactMatches.length > 0 || handleMatches.length > 0;
  const readTyped = !!filter && (!hasMatches || (!!typedHandle && !handleMatches.includes(typedHandle)));
  const recipientOf = async (text) => {
    if (giftFromLink(text)) return { icon: REDEEM_ICON, title: "Gift link", meta: "Claim it into this wallet" };
    const handle = NAMES ? handleFromInput(text) ?? tipFromLink(text, location.href) : null;
    if (handle) return { icon: SEND_ICON, title: `@${handle}`, meta: "Tip on X" };
    const normalized = normalizeScannedPayment(text);
    if (!normalized) return null;
    const rails = wallet.withdrawals.available || wallet.lightning.available;
    // As `resolve` reads them: where Lightning is not paid out to, only an
    // invoice written as one is counts as one, to be refused by name.
    const lightningName = lightningAddress(normalized);
    const invoice = wallet.lightning.available ? isLightningInvoice(normalized) : BOLT11_FORM.test(normalized);
    if (rails && (lightningName || invoice)) return { icon: BOLT_ICON, title: lightningName ?? shortAddress(normalized), meta: "Lightning" };
    if (rails && (await wallet.withdrawals.isAddress(normalized).catch(() => false))) return { icon: BITCOIN_ICON, title: shortAddress(normalized), meta: "Bitcoin" };
    const request = await wallet.parseRequest(normalized).catch(() => null);
    if (!request?.address) return null;
    return { icon: SEND_ICON, title: (request.mailbox && nameAtMailbox(request.mailbox)) || shortAddress(request.address), meta: "Payment request" };
  };
  useEffect(() => {
    const text = query.trim();
    if (!readTyped) {
      setTypedRecipient(null);
      return;
    }
    let current = true;
    recipientOf(text).then((found) => current && setTypedRecipient(found && { text, ...found }), () => current && setTypedRecipient(null));
    return () => { current = false; };
  }, [query, readTyped]);
  const shownTyped = readTyped && typedRecipient?.text === query.trim() ? typedRecipient : null;
  // An explicit @handle can be entered even if the same text matches a
  // contact's name. A name search only filters the list.
  const enterTyped = () => {
    if ((!readTyped && !typedHandle) || reading || replaced) return;
    resolve(query.trim());
  };
  // The field is focused as it opens: a paste focuses it in the tap itself,
  // for iOS's keyboard; a list's errors reopen it after the read.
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
      setListErrors(null);
      setTyping(true);
    });
    typedField.current?.focus({ preventScroll: true });
  };

  // A payee read whose payee and attribution the wallet has not decided yet,
  // or decided in a wallet other than Send's (a draft kept from another).
  // On the review of a list, any of its payments.
  const undecided = (r) => !!r && !r.withdraw && (!("payee" in r) || !sameView(r.view, sendView));
  const deciding = undecided(recipient) || (mode === "list" && payments.some((p) => undecided(p.recipient)));
  // A payee decided before Send's wallet was known (typed while the wallet
  // was still loading) is decided again once it is: under no wallet its
  // decision stands for none, and the slide would wait on it for good.
  useEffect(() => {
    if (!sendView) return;
    if (undecided(recipient)) decide(padText.current, recipient, { read: reads.current, id: payments[at]?.id, tell: !payments[at]?.pasted });
    payments.forEach((p, i) => {
      if ((mode === "list" || i !== at) && undecided(p.recipient)) decide(p.address, p.recipient, { id: p.id, tell: !p.pasted });
    });
  }, [sendView]);
  // Check the payee on the pad: false, with the reason shown, when it
  // cannot be paid.
  const ready = () => {
    if (reading || deciding) {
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
  // carries no card. Nor a Payment request from someone who is no contact
  // (`listed.introduced`): it is paid as they are, telling them nothing,
  // whatever the setting.
  // Whom payment `p` can tell it was the payer (`attribution`, the contact
  // the wallet names): nobody for a Payment request from someone who is no
  // contact (`listed.introduced`), even where a contact also asked at its
  // mailbox. That payment is anonymous: every switch and every intent
  // reads its Tell from here, so none offers or carries one.
  const attributionOf = (p) => (p.listed?.introduced ? null : p.recipient?.attribution ?? null);
  const faucetUnknown = !!faucet && !faucet.mailbox;
  const isFaucet = (p) => p.address === faucet?.request || (!!faucet?.mailbox && p.recipient?.mailbox === faucet.mailbox);
  const attachable = (p) => !!p.recipient && !p.recipient.withdraw && p.recipient.attachable === true && !attributionOf(p) && !!p.recipient.courier && !faucetUnknown && !isFaucet(p) && !p.listed?.introduced;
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
  // On the review of a list every payment is on screen at once, under its
  // one pair of switches: each is seen once the wallet has decided it, and
  // is told (it has an attribution) and carries a card (it can take one)
  // as those switches say. The slide's terms (`slideTerms`) hold every
  // payee's decision. A change resets the slide before it can confirm
  // terms the user has not reviewed.
  const padShown = mode === "pad" && !!recipient && !reading && !deciding;
  const termsShown = (p) => ({ attribution: attributionOf(p)?.contact ?? null, attachable: attachable(p) });
  const seen = (p) => (mode === "list" ? !!p.recipient && !undecided(p.recipient)
    : !!p.shown && p.shown.attribution === termsShown(p).attribution && p.shown.attachable === termsShown(p).attachable);
  const told = (p) => seen(p) && !!attributionOf(p) && (mode === "list" ? manyTell : (p.tell ?? false));
  const carries = (p) => seen(p) && (mode === "list" ? attachable(p) && (manyAttach ?? shareCard === true) : attachChoice(p));
  // The terms a slide confirms for payment `p`, as the pad showed them: its
  // request and amount, whom it tells (the contact the Tell switch names,
  // while on) and whether it carries a card (neither, for one whose
  // switches were not shown as they now stand), in Send's wallet
  // (`sendView`), which decided its payee (`undecided` holds the slide
  // for one decided under any other).
  const termsOf = (p) => ({
    id: p.queued, to: p.address, amount: p.amount,
    disclosure: { tell: told(p) ? attributionOf(p).contact : null, attach: carries(p) },
    view: sendView, requireUnpaid: p.requireUnpaid === true, listed: p.listed ?? null,
  });
  // Each payment's intent as this slide confirms it, kept on its entry
  // (`slid`) for Retry and a slide again; a payment whose terms are not
  // what its last slide confirmed gets a new one.
  // Null, with the reason shown, where a payment has no wallet read to be
  // made in yet (nothing of the wallet is on screen). Built as the slide
  // completes (`slideIntents`), and kept on the entries (`keepIntents`)
  // as the payment is handed over.
  const slideIntents = (list) => {
    try {
      return list.map((p) => intentFor(termsOf(p), p.slid));
    } catch {
      setStatus("The wallet is still opening");
      shake();
      return null;
    }
  };
  const keepIntents = (list, intents) => {
    setPayments((now) => now.map((p) => {
      const i = list.findIndex((q) => q.id === p.id);
      return i < 0 ? p : { ...p, slid: intents[i] };
    }));
  };

  // The payments with the pad's own taken in; on the review of a list,
  // where the pad holds none of them, the payments as they are.
  const withPad = (kept = false) => mode === "list" ? payments : payments.map((p, i) => i === at ? {
    ...p, address, amount: sats, recipient, kept, shown: padShown ? termsShown({ address, recipient, listed: p.listed }) : p.shown ?? null,
    tell: tell ?? (attributionOf({ recipient, listed: p.listed }) ? false : null),
    attach: kept ? attachChoice({ address, recipient, attach, listed: p.listed }) : attach,
  } : p);

  // The payments as they stand, for a send's failure to give back (its
  // Review payments, Queue and Retry read them), unless they were sent or
  // none has a payee yet. Kept current after every render, since a Send
  // opened again while this one fades out reads it during its first
  // render, before this one is gone. A plain opening does not read it.
  // A destination still on the page before a withdrawal's review is not
  // kept: it has not been continued to.
  // The review of a list keeps its handles and switches with its payments
  // (`many`), and is given back as that review.
  useEffect(() => {
    if (!present || !draft) return;
    const list = mode === "list" ? payments
      : mode === "leaving" ? withPad().map((p, i) => (i === at ? { ...p, address: "", recipient: null } : p)) : withPad();
    const leaving = submitting || queued ? null
      : mode === "list" ? { list, at: 0, many: true, tips, tipLimits, manyTell, manyAttach } : { list, at };
    draft.current = leaving && (leaving.list.some((p) => p.address) || leaving.tips?.length) ? leaving : null;
  });

  // The payments as they stand: the pad's own as it is, and on the first
  // step the one being chosen as it was kept, if it was.
  const standing = withPad();
  const listed = standing.map((p, i) => ({ ...p, i })).filter((p) => p.address && (p.recipient || p.kept));

  // Put payment `i` on the pad. Listed entries (`listedRead`) have already
  // been parsed for this network. Other entries follow the usual recipient
  // read.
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
    amount.set(payment.amount);
    if (!payment.address) entryAmount.current = payment.amount;
    move(payment.address ? "pad" : "to");
    setConfirmation((value) => value + 1);
    if (listedRead(payment) && payment.recipient) {
      setRecipient(payment.recipient);
      setRequested(payment.recipient.amount == null ? null : Number(payment.recipient.amount));
      setReading(false);
      if (undecided(payment.recipient)) decide(payment.address, payment.recipient, { read: reads.current, id: payment.id, tell: !payment.pasted });
    } else if (payment.address) {
      resolve(payment.address, { preserve: true, scanned: payment.recipient?.scanned });
    } else {
      setReading(false);
    }
  };

  // Open the review of a list on the payments `list` and the handles
  // `handles` (`tips`), with nothing on the pad: each is given its amount
  // in its own box there.
  const showList = (list, handles = [], limits = null) => {
    reads.current += 1;
    setPayments(list);
    setAt(0);
    setTips(handles);
    setTipLimits(limits);
    setTypedAmounts({});
    setRecipientError("");
    setStatus("");
    setSendError("");
    setRequested(null);
    setRecipient(null);
    setAddress("");
    setReading(false);
    amount.set(0, true);
    setConfirmation((value) => value + 1);
    move("list");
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

  // A list's entries (`values`), each read as a payment of a batch: an
  // ordinary request, link or `scsv:` request, with the amount it fixes
  // (`{ value, address, recipient, amount }`), or why it cannot be one
  // (`{ value, error }`, `unread` where it reads as no request at all).
  // A receiving address already in `known`, or earlier in the list, is a
  // duplicate. `rails`: a Bitcoin or Lightning destination, or an X
  // handle, is refused as made on its own, as a batch refuses it at the
  // slide.
  const readListEntries = async (values, known = [], { rails = false } = {}) => {
    const seen = new Set(known);
    const one = async (value) => {
      const request = ordinaryListRequest(value);
      try {
        const recipient = request && await wallet.parseRequest(request);
        if (recipient?.address) {
          const fixed = Number(recipient.amount ?? 0);
          if (recipient.amount != null && (!Number.isSafeInteger(fixed) || fixed <= 0)) return { error: "Invalid requested amount" };
          return { address: request, recipient, amount: fixed };
        }
      } catch {}
      if (rails) {
        const { meta } = (await recipientOf(value).catch(() => null)) ?? {};
        if (meta === "Bitcoin") return { error: "A withdrawal is made on its own" };
        if (meta === "Lightning") return { error: "A Lightning payment is made on its own" };
        if (meta === "Tip on X") return { error: "A tip is made on its own" };
      }
      return { error: "Use a Glass payment request", unread: true };
    };
    const rows = await Promise.all(values.map(one));
    return rows.map((row, n) => {
      if (row.error) return { ...row, value: values[n] };
      if (seen.has(row.recipient.address)) return { value: values[n], error: "Duplicate recipient" };
      seen.add(row.recipient.address);
      return { ...row, value: values[n] };
    });
  };

  const submitRequests = async (text, { editingList = false } = {}) => {
    const read = ++reads.current;
    // One request to an entry, numbered as the editor lists them.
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
    const parsed = await readListEntries(lines.map(({ value }) => value));
    if (read !== reads.current) return;
    // A list corrected down to one line that is no ordinary request is
    // read as a request entered on its own would be: a gift or withdrawal
    // destination. One that does not read comes back to the field, still as
    // a list being corrected: the next attempt is checked against the
    // draft, and its text is kept if it fails too.
    if (parsed.length === 1 && parsed[0].unread) return single();
    setReading(false);

    const errors = parsed.flatMap((row, n) => (row.error ? [{ entry: lines[n].line, message: row.error }] : []));
    if (errors.length) {
      setTyped(text);
      setListErrors(errors);
      setTyping(true);
      return;
    }

    // Several are the review of a list, each amount typed in its own box;
    // one left after corrections is reviewed on the pad.
    const imported = parsed.map(({ address, recipient, amount }) => ({
      ...fresh(), address, recipient, amount, kept: amount > 0, pasted: true,
    }));
    setTyping(false);
    if (imported.length === 1) show(0, imported);
    else showList(imported);
    for (const p of imported) decide(p.address, p.recipient, { id: p.id });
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

  // The payee kept whose Edit and Remove are open, one at a time.
  const [openPayee, setOpenPayee] = useState(null);

  // Send to multiple recipients: the tab open (`manyKind`), the chips it
  // has collected (`chips`: `{ key, label, value }` for a contact's card,
  // with `row`, the request it read as, for an address, or `{ key, label,
  // handle }` for an X handle), and the text in its box (`manyText`): on
  // Contacts the filter, or an `@handle` to add; on Addresses the entry
  // being typed. Entries pasted or typed are read as they are finished
  // (`manyPending` reads, in turn, through `manyQueue`); `manyErrors`, what
  // could not be added or continued with. A tab switched, or the page left,
  // drops all of it, and a read begun before (`manyGen`) adds nothing.
  // `manyKept`: the review's payments and handles as they stood when its ×
  // came back here, whose amounts a payee still chosen keeps at Continue.
  const [manyKind, setManyKind] = useState("contacts");
  const [chips, setChipsShown] = useState([]);
  const chipsNow = useRef(chips);
  const setChips = (next) => {
    chipsNow.current = next;
    setChipsShown(next);
  };
  const [manyText, setManyText] = useState("");
  const [manyErrors, setManyErrors] = useState([]);
  const [manyPending, setManyPending] = useState(0);
  const manyGen = useRef(0);
  // Edits to the box's text, counted: a Continue that reads the entry left
  // in it goes on only where nothing was typed while it read.
  const manyEdits = useRef(0);
  const manyQueue = useRef(Promise.resolve());
  const manyField = useRef(null);
  const manyKept = useRef({ payments: [], tips: [] });
  // Whether a tip list saved in this browser has not been sent (or cleared)
  // yet, as asked when the page opened and at Continue: the page offers it
  // (`onTipList`), and handles cannot be tipped until it is done with.
  const [savedTipList, setSavedTipList] = useState(false);
  const clearMany = () => {
    manyGen.current += 1;
    setChips([]);
    setManyText("");
    setManyErrors([]);
    setManyPending(0);
  };
  const askSavedTipList = () => {
    if (!onTipList || !NAMES || !sendView) return;
    const gen = manyGen.current;
    Promise.resolve().then(() => NAMES.as(sendView).loadTipBatch?.())
      .then((saved) => { if (gen === manyGen.current) setSavedTipList(!!saved?.draft); }, () => {});
  };
  const openMany = () => {
    if (replaced) return;
    clearMany();
    manyKept.current = { payments: [], tips: [] };
    setManyKind("contacts");
    go("many");
    askSavedTipList();
  };
  // Another tab: what the one before collected is dropped, never mixed in.
  const switchMany = (kind) => {
    if (kind === manyKind) return;
    clearMany();
    setManyKind(kind);
    manyField.current?.focus({ preventScroll: true });
  };
  // Back to Send to: nothing collected or listed is kept.
  const leaveMany = () => {
    clearMany();
    manyKept.current = { payments: [], tips: [] };
    setTips([]);
    setTipLimits(null);
    setManyTell(false);
    setManyAttach(null);
    setOpenPayee(null);
    show(0, [fresh()]);
  };
  // The chip a contact or a handle gives, and whether it is chosen.
  const contactChip = (c) => ({ key: `contact:${c.id}`, label: c.name, value: c.card });
  const handleChipOf = (handle) => ({ key: `x:${handle}`, label: `@${displayHandle(handle)}`, handle });
  const chipChosen = (chip) => chips.some((k) => k.key === chip.key);
  const toggleChip = (chip) => {
    setManyErrors([]);
    setManyText("");
    setChips(chipChosen(chip) ? chips.filter((k) => k.key !== chip.key) : [...chips, chip]);
  };
  const removeChip = (key) => {
    setManyErrors([]);
    setChips(chipsNow.current.filter((k) => k.key !== key));
  };
  // Entries finished on Addresses, read in turn, each against the chips
  // there are by then.
  // Resolves to how many were refused (null where the page moved on).
  const addRequests = (values) => {
    const gen = manyGen.current;
    setManyPending((n) => n + 1);
    const read = manyQueue.current.then(async () => {
      if (gen !== manyGen.current) return null;
      const rows = await readListEntries(values, chipsNow.current.map((k) => k.key), { rails: true });
      if (gen !== manyGen.current) return null;
      setManyPending((n) => n - 1);
      setChips([...chipsNow.current, ...rows.filter((row) => !row.error).map((row) => ({ key: row.recipient.address, label: shortAddress(row.recipient.address), value: row.address, row }))]);
      const refused = rows.filter((row) => row.error).map((row) => ({ value: row.value, message: row.error }));
      if (refused.length) setManyErrors((errors) => [...errors, ...refused]);
      return refused.length;
    }).catch(() => null);
    manyQueue.current = read;
    return read;
  };
  // The handle typed on Contacts (`@handle`, read as Send to reads one),
  // where the network has a batch tip service; null for anything else.
  const canBatchTips = !!onTipList && !!NAMES;
  const typedManyHandle = canBatchTips && manyKind === "contacts" ? handleFromInput(manyText) : null;
  // The box's text. On Contacts it filters the list; on Addresses each
  // entry finished by a line break, a space or a comma (or by `finish`:
  // Enter, a paste, leaving the box) is taken from it and read.
  // Resolves, where entries were finished, to how many were refused.
  const typeMany = (text, finish = false) => {
    manyEdits.current += 1;
    setManyErrors([]);
    if (manyKind === "contacts") return setManyText(text);
    const { done, draft } = listParts(finish ? `${text}\n` : text, { spaces: true });
    setManyText(draft);
    if (!done.length) return Promise.resolve(0);
    return addRequests(done);
  };
  // On Addresses, an entry typed or pasted in full with nothing after it
  // counts as one more: Continue reads it first, as a separator would.
  const manyTrailing = manyKind === "paste" && manyText.trim() ? 1 : 0;
  // Enter on Contacts: an `@handle` typed is added as a chip.
  const enterMany = () => {
    if (!typedManyHandle) return false;
    const chip = handleChipOf(typedManyHandle);
    setManyErrors([]);
    setManyText("");
    if (!chipChosen(chip)) setChips([...chipsNow.current, chip]);
    return true;
  };
  const handleChips = chips.filter((k) => k.handle);
  const tooManyHandles = handleChips.length > MAX_TIP_RECIPIENTS;

  // The handles chosen, read as the tip list reads them before its review:
  // each checked on X (one X says has no account is refused) and its route
  // asked of the tip service, then the wallet's room for them. `{ rows,
  // limits }`, or `{ errors }` (`[{ value?, message }]`) where any could not
  // be read, or where a saved tip list is still to be sent (`saved`).
  const readHandles = async (handles) => {
    if (!sendView) return { errors: [{ message: "The wallet is still opening" }] };
    const names = NAMES.as(sendView);
    try {
      if ((await names.loadTipBatch?.())?.draft) {
        return { saved: true, errors: [{ message: "A tip list saved earlier has not been sent. Send or clear it before tipping more handles." }] };
      }
      const live = await Promise.all(handles.map((handle) => Promise.resolve(NAMES.profile?.(handle)).catch(() => null)));
      const errors = [];
      const rows = [];
      for (const [i, handle] of handles.entries()) {
        if (live[i]?.state === "missing") {
          errors.push({ message: noXAccount(handle) });
          continue;
        }
        try {
          const found = await names.resolve(handle);
          rows.push({
            handle,
            ...confirmedRoute(found),
            name: tipProfile(found, live[i]).name || "",
          });
        } catch (e) {
          if (e?.walletChanged) setChangedSeen(true);
          errors.push({ message: namesErrorMessage(e, handle) });
        }
      }
      if (errors.length) return { errors };
      const limits = await names.batchLimits();
      return { rows, limits };
    } catch (e) {
      if (e?.walletChanged) setChangedSeen(true);
      return { errors: [{ message: namesErrorMessage(e) }] };
    }
  };

  // Continue with N: the review of the list, every payee on it with its
  // own amount box (one its request fixes shows that amount). On Contacts
  // the contacts' cards are read and the handles' routes checked first;
  // what cannot be paid stays on the page with the reason. A payee listed
  // before, and still a chip, keeps its amount.
  const continueMany = async () => {
    if (!(chips.length + manyTrailing) || manyPending || tooManyHandles || replaced) return;
    const gen = manyGen.current;
    const kept = manyKept.current;
    if (manyKind === "paste") {
      // The entry left in the box is read first: one refused stays, with
      // why, and nothing goes on. Nor does it where the box was typed in
      // while the entry read: what was typed is read as any entry is, and
      // Continue is pressed again.
      if (manyTrailing) {
        const read = typeMany(manyText, true);
        const edits = manyEdits.current;
        if ((await read) !== 0 || edits !== manyEdits.current) return;
      }
      if (gen !== manyGen.current || !chipsNow.current.length) return;
      const entries = chipsNow.current.map((k) => kept.payments.find((p) => p.pasted && p.address === k.row.address) ?? {
        ...fresh(), address: k.row.address, recipient: k.row.recipient, amount: k.row.amount, kept: k.row.amount > 0, pasted: true,
      });
      setOpenPayee(null);
      showList(entries);
      for (const p of entries) if (!kept.payments.includes(p)) decide(p.address, p.recipient, { id: p.id, tell: false });
      return;
    }
    const people = chips.filter((k) => !k.handle);
    const handles = chips.filter((k) => k.handle).map((k) => k.handle);
    setManyErrors([]);
    setManyPending(1);
    const rows = await readListEntries(people.map((k) => k.value));
    if (gen !== manyGen.current) return;
    const refused = rows.flatMap((row, n) => (row.error ? [{ value: people[n].label, message: row.error }] : []));
    const read = handles.length ? await readHandles(handles) : { rows: [], limits: null };
    if (gen !== manyGen.current) return;
    setManyPending(0);
    if (read.saved) setSavedTipList(true);
    if (refused.length || read.errors) return setManyErrors([...refused, ...(read.errors ?? [])]);
    const entries = rows.map((row, n) => kept.payments.find((p) => p.chosen === people[n].key && p.address === row.address) ?? {
      ...fresh(), address: row.address, recipient: row.recipient, amount: row.amount, kept: row.amount > 0, chosen: people[n].key,
    });
    const tipRows = read.rows.map((row) => ({ ...row, amount: kept.tips.find((t) => t.handle === row.handle)?.amount ?? 0 }));
    setOpenPayee(null);
    showList(entries, tipRows, read.limits);
    for (const p of entries) if (!kept.payments.includes(p)) decide(p.address, p.recipient, { id: p.id, tell: true });
  };

  // The review of a list's ×: back to Send to multiple recipients, a chip
  // for each payee and handle on the review (`list`, `handles`), their
  // amounts kept for Continue. With none left, the page opens empty.
  const backToMany = (list = payments, handles = tips) => {
    cancelRead();
    const kind = list.some((p) => p.pasted) ? "paste" : "contacts";
    clearMany();
    manyKept.current = { payments: list, tips: handles };
    setManyKind(kind);
    setChips(kind === "paste"
      ? list.map((p) => ({ key: p.recipient.address, label: shortAddress(p.recipient.address), value: p.address, row: { address: p.address, recipient: p.recipient, amount: Number(p.recipient.amount ?? 0) } }))
      : [
          ...list.map((p) => ({ key: p.chosen || p.recipient.address, label: contacts.find((c) => `contact:${c.id}` === p.chosen)?.name ?? label(p), value: p.address })),
          ...handles.map((t) => handleChipOf(t.handle)),
        ]);
    setPayments([fresh()]);
    setAt(0);
    setTips([]);
    setStatus("");
    setSendError("");
    move("many");
    askSavedTipList();
  };

  // Leaving the review of one payment by the frame's × (or by the review's
  // own × where Send has no frame): the payment is dropped, and Send asks
  // who to pay again.
  const abort = () => {
    setOpenPayee(null);
    clearMany();
    show(0, [fresh()]);
  };

  // Remove on the review of one payment: it is dropped, and Send asks who
  // to pay again.
  const drop = () => {
    if (mode === "to" && listRead.current === reads.current) cancelRead();
    show(0, [fresh()]);
  };

  // A review row's amount box accepts whole sats and keeps the text
  // as typed. Before editing, it shows the row's saved amount.
  const rowKey = (row) => (row.handle ? `x:${row.handle}` : `p:${row.id}`);
  const boxText = (row) => typedAmounts[rowKey(row)] ?? (row.amount ? String(row.amount) : "");
  const typeRowAmount = (row, text) => {
    if (submitting || !/^\d*$/.test(text) || text.length > MAX_SATS_DIGITS) return;
    const sats = Number(text);
    setTypedAmounts((now) => ({ ...now, [rowKey(row)]: text }));
    setStatus("");
    if (row.handle) setTips((list) => list.map((t) => (t.handle === row.handle ? { ...t, amount: sats } : t)));
    else setPayments((list) => list.map((p) => (p.id === row.id ? { ...p, amount: sats, kept: sats > 0 } : p)));
  };
  // Remove on the review of a list: the row is dropped; with none left,
  // back to the page.
  const dropListed = (key) => {
    if (submitting) return;
    const list = payments.filter((p) => rowKey(p) !== key);
    const handles = tips.filter((t) => rowKey(t) !== key);
    setStatus("");
    setConfirmation((value) => value + 1);
    if (!list.length && !handles.length) return backToMany(list, handles);
    setPayments(list);
    setTips(handles);
  };
  const listTotal = payments.reduce((sum, p) => sum + p.amount, 0) + tips.reduce((sum, t) => sum + t.amount, 0);
  const claimableTips = tips.filter((t) => t.route === "escrow").length;
  // Why the review of a list cannot be slid for as it stands, or "": an
  // amount still to be typed, a total past the balance, more claimable
  // tips than the wallet has room for.
  const listRefusal = () => {
    if (!payments.length && !tips.length) return "Choose a recipient";
    if ([...payments, ...tips].some((row) => !(row.amount > 0))) return "Choose an amount for each payment";
    if (balance !== null && listTotal > balance) return "Not enough balance";
    if (tipLimits && claimableTips > tipLimits.escrows) return `This wallet has room for ${tipLimits.escrows} more claimable tips`;
    return "";
  };
  const listReady = () => {
    if (reading || deciding) {
      shake();
      return false;
    }
    const refusal = listRefusal();
    if (refusal) {
      setStatus(refusal);
      shake();
      return false;
    }
    if (payments.some((p) => !p.recipient?.address || p.recipient.withdraw)) {
      setStatus("Check each payment before sending");
      shake();
      return false;
    }
    // A list refuses a repeated receiving address when it is read; any
    // that reaches the review all the same is refused here.
    const paid = new Set();
    if (payments.some((p) => paid.size === paid.add(p.recipient.address).size)) {
      setStatus("Two payments have the same recipient");
      shake();
      return false;
    }
    return true;
  };
  // What the slide on the review of a list confirms: its payments, one
  // payment or a batch on one sigil, each its intent (`reviewed`), whom it
  // tells and whether it carries a card as the review's switches say; and
  // its handles (`tips`), each with its own amount and the route confirmed
  // at Continue, tipped after the payments as one tip list.
  const listPayment = () => {
    if (!listReady()) return null;
    const batch = payments.map((p) => ({ ...p, kept: true }));
    const intents = batch.length ? slideIntents(batch) : [];
    if (!intents) return null;
    const handed = batch.map((p, i) => ({ ...p, tell: told(p), attach: carries(p), reviewed: intents[i] }));
    const paid = handed.length > 1 ? { batch: handed }
      : handed.length ? (({ address, amount, queued, intent, tell, attach, reviewed, recipient }) => ({ address, amount, queued, intent, tell, attach, choices: { tell, attach }, reviewed, recipient }))(handed[0])
      : {};
    const tipped = tips.length
      ? { tips: { recipients: tips.map(({ handle, route, address, user_id, key, name, amount }) => ({ handle, route, address, ...(route === "account" ? { user_id, key } : {}), name: name || "", amount })), view: sendView } }
      : {};
    return { list: batch, intents, payment: { ...paid, ...tipped } };
  };

  // Onboard someone new: Gift's page, the amount typed there, its funding
  // slide offered once there is one.
  const openGift = () => {
    if (!present || replaced || activeGiftReview.current) return;
    cancelRead();
    setSendError("");
    setRecipientError("");
    amount.set(0, true);
    const review = { amount: 0 };
    activeGiftReview.current = review;
    setGiftReview(review);
    setGiftKind("link");
    move("amount");
  };

  // A drag that ends after the page is closed, an amount edit, or leaving
  // Send cannot confirm. Claim the current review synchronously so funding
  // starts once even if the slider's handler is called again.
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
      entryAmount.current = 0;
      amount.set(0);
      return true;
    };
    onGift(funding.amount, sendView).then(
      (link) => {
        if (!finish()) return;
        setGift({ link, amount: funding.amount });
        move("link");
      },
      () => {
        if (!finish()) return;
        // A refused response can follow submission. The wallet keeps the
        // attempt in Activity so the payer can check it before trying again.
        // Onboard's page stays, for a new amount.
        const review = { amount: 0 };
        activeGiftReview.current = review;
        setGiftReview(review);
        setSendError("Could not confirm gift funding. Check Activity before trying again.");
      },
    );
    return true;
  };

  // The tip review opens with the handle that Send is checking.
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

  // The handle typed changed: where it goes is not known until it is
  // checked again.
  const typeTip = (value) => {
    if (reading) cancelRead();
    setTipTyped(value);
    setTipTo(null);
    setTipError("");
    setKeyChanged(null);
  };
  const validTipAmount = (amount) => {
    if (amount && !exceeds(amount)) return true;
    setSendError(!amount ? "Choose an amount" : "Not enough balance");
    shake();
    return false;
  };

  // A tip of `amount` to `route`, as the tip service read it. The route
  // shown is the route paid: the wallet refuses the tip if the handle
  // resolves elsewhere by the time it goes. It is paid in the wallet whose
  // view the route was read under (`tipView`). A handle X says has no
  // account is never tipped.
  const tipRoute = (route, amount) => {
    if (!present || !activeGiftReview.current || submitting || replaced || reading ||
        mode !== "amount" || giftKind !== "tip" || !route || route.profile?.state === "missing") return false;
    if (!validTipAmount(amount)) return false;
    // Its profile goes with it, kept for the suggestions and Activity once
    // the wallet has made the payment (`sendTip`).
    const keep = route.profile?.state === "found" || (route.profile?.state === "registered" && route.profile.name) ? { profile: route.profile } : {};
    // A registered handle shown with no address is confirmed by the
    // account shown (`account`): the tip takes its bundle.
    const account = route.registered && !route.tipAddress && route.tipAccount ? { account: route.tipAccount } : {};
    return dispatch({ tip: { handle: route.tip, amount, registered: route.registered, address: route.registered ? route.tipAddress : null, view: route.tipView, ...account, ...keep } });
  };
  // Check an edited or suggested handle before enabling the slide. Lock the
  // amount during the read so the reviewed terms are stable.
  const readTipForReview = (handle, { within = null, before } = {}) => {
    if (!handle || !present || submitting || replaced || reading) return false;
    const read = ++reads.current;
    setTipEntry(read);
    setReading(true);
    setSendError("");
    Promise.resolve(before?.())
      .then(() => (read === reads.current ? resolve(`@${handle}`, { preserve: true, read, within }) : undefined))
      .then(() => {
        setTipEntry((entry) => (entry === read ? null : entry));
      });
    return true;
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
    // On the review of a list the others stay listed, as they are.
    if (mode === "list") {
      const list = payments.filter((p) => !removed.has(p.queued) && !sent.has(p.id));
      if (list.length === payments.length) return;
      setStatus("");
      setConfirmation((value) => value + 1);
      if (!list.length && !tips.length) return show(0, [fresh()]);
      setPayments(list);
      return;
    }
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
    if (!next.address) entryAmount.current = next.amount;
    move(next.address ? "pad" : "to");
  };

  // Whom a payment tells, or whether a card can go, changed since the slide
  // (the wallet refused it, unmade): every payee is decided again, and
  // until each is no slide is offered, for one payment or a batch, so the
  // next slide confirms the terms as they are now.
  const undecide = ({ payee: _payee, attribution: _attribution, attachable: _attachable, view: _view, ...rest }) => rest;
  const decideAgain = () => {
    if (mode === "list") {
      const listed = payments.filter((p) => p.recipient && !p.recipient.withdraw);
      setPayments((list) => list.map((p) => (listed.some((o) => o.id === p.id && o.recipient === p.recipient) ? { ...p, recipient: undecide(p.recipient) } : p)));
      for (const p of listed) decide(p.address, p.recipient, { id: p.id, tell: !p.pasted });
      return;
    }
    if (recipient && !recipient.withdraw) {
      setRecipient((shown) => (shown === recipient ? undecide(shown) : shown));
      decide(padText.current, recipient, { read: reads.current, tell: !payments[at].pasted });
    }
    const listed = payments.filter((p, i) => i !== at && p.recipient && !p.recipient.withdraw);
    setPayments((list) => list.map((p) => (listed.some((o) => o.id === p.id && o.recipient === p.recipient) ? { ...p, recipient: undecide(p.recipient) } : p)));
    for (const p of listed) decide(p.address, p.recipient, { id: p.id, tell: !p.pasted });
  };

  const dispatch = (payment) => {
    if (attempt.current && !attempt.current.closed) return false;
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
        resolve(payment.withdraw.to, { preserve: true, warn: false });
        return;
      }
      if (disclosureChanged) decideAgain();
      // A tip refused because its handle resolves elsewhere now: the
      // handle is checked again, amount kept, and Tip on X shows where the
      // tip goes now, under the alert. Sending to it requires a new
      // confirmation. A check
      // that fails (a wallet changed since its address was kept) says why
      // in the row. It is read for the wallet the tip was confirmed in, so
      // it is refused if another is installed since.
      if (payment.tip && failure?.routeChanged) {
        setTipEntry(null);
        resolve(`@${payment.tip.handle}`, { preserve: true, within: payment.tip.view });
      }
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
  // it, and the handle checked again so its new route can be reviewed.
  // An amount the tip could not be made for is refused first, and nothing
  // is forgotten. Refused if another wallet is installed: the check again
  // then fails as any check does.
  const checkNewWallet = () => {
    if (!validTipAmount(sats)) return;
    const { handle, view } = keyChanged;
    readTipForReview(handle, {
      within: view,
      before: async () => {
        setKeyChanged(null);
        await NAMES.as(view).forget(handle).catch(() => {});
      },
    });
  };

  // Closes Gift's row, cancelling a read it waits on, so a tip entered
  // and not yet sent never goes.
  // Leaving Onboard's page returns to Send to, its amount dropped.
  const leaveGift = () => {
    if (activeGiftReview.current?.funding || submitting) return;
    restoreGiftFocus.current = true;
    if (reading) cancelRead();
    cancelGift();
    setSendError("");
    amount.set(entryAmount.current, true);
    move("to");
  };

  // Leaving the page before a withdrawal's review (the frame's ×): nothing
  // of the destination is kept, and Send to shows again.
  const leaveWarning = () => {
    cancelRead();
    setAddress("");
    setRecipient(null);
    setRequested(null);
    setStatus("");
    setBridge(null);
    setPayout(null);
    setSendError("");
    setRecipientError("");
    setPayments((list) => list.map((p, i) => (i === at ? { ...p, intent: {}, queued: undefined, slid: null, requireUnpaid: false, listed: null, kept: false, pasted: false, chosen: false, shown: null } : p)));
    amount.set(entryAmount.current, true);
    move("to");
  };
  const closeGift = !closeRef && giftReview && <FlatClose label="Close gift" disabled={giftFunding || submitting} onClick={leaveGift} />;

  // Under the warning for a Bitcoin address withdrawn to before: take a
  // new one, or go on with this one all the same, the amount chosen kept.
  // Try again, for a withdrawal whose bridge could not be asked: the same
  // destination and amount.
  const bridgeRetryChoice = bridgeRetry && recipientError && !reused && (
    <TextAction
      icon={CHECK_ICON}
      onClick={() => {
        const { address: to, reuse } = bridgeRetry;
        setTyping(false);
        resolve(to, { preserve: true, warn: false, reuse });
      }}
    >
      Try again
    </TextAction>
  );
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
          resolve(reused.address, { preserve: true, reuse: true, warn: reused.warn });
        }}
      >
        Use anyway
      </TextAction>
    </div>
  );

  const withdrawal = () => ({ withdraw: { to: recipient.withdraw, amount: sats, gate: bridge.gate ?? null, owner: bridge.owner, view: bridge.view, ...(recipient.reuse ? { reuse: true } : {}) } });
  // Lightning is paid to the Lightning payout service, under the view its
  // terms were answered with: the address, or the canonical invoice.
  // A Lightning address goes with its payment details as shown here, and is
  // paid only while it gives the same.
  const lightningPayment = () => ({ lightning: { to: recipient.withdraw, amount: recipientSats, ...(requested == null && feeCap ? { budget: sats } : {}), feeCap, view: payout.view, ...(recipient.lightning?.address ? { metadata: recipient.lightning.metadata } : {}), ...(payout.bridge ? { gate: payout.bridge.gate, owner: payout.bridge.owner } : {}) } });
  // The bridge whose gate the unlock step is for: the one asked for a
  // waiting withdrawal or a Bitcoin address, or for a Lightning payment
  // whose service takes its tokens.
  const unlockBridge = !start.unlock && recipient?.lightning ? payout?.bridge ?? null : bridge;
  // Whether what it unlocks can be a Lightning payment, which can also take
  // the token of one that came back. A sign-in back for a new withdrawal
  // (no `payment`) does not say which it is: the slide asks again.
  const unlockLightning = start.unlock ? start.unlock.payment == null : !!recipient?.lightning;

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
      // Back from a sign-in for a new withdrawal: the App opens Send filled
      // in with it (`continueWithdrawal`), for a slide of its own.
      if (start.unlock.payment == null) return onUnlocked?.();
      withdrawalDrafts.clear(bridge?.owner);
      onUnlocked?.();
      return onDone();
    }
    // The withdrawal the slide asked for goes out with the token just
    // earned, with no second slide. From the pad, where a refusal's reason
    // shows; an invoice that expired meanwhile moves on to the first step.
    // Submit once the review is shown again (`unlockedSend`).
    // Lightning's routing fee is quoted again on the review, so it is slid
    // for again, with that quote shown.
    const quoted = !!recipient?.lightning;
    go("pad");
    if (!quoted) setUnlockedSend(true);
  };
  const [unlockedSend, setUnlockedSend] = useState(false);
  // Post on X or Copy text: the user is going to X, and this withdrawal is
  // kept to fill Send in again if the page is reloaded meanwhile, written
  // before this returns, so before X opens (a phone may stop the wallet's
  // tab as soon as it does). Only a prefill: no approval is kept with it.
  // This flow then works from it (`prefilled`), as one opened from it does,
  // and leaving it drops it; another flow leaves it alone.
  const prefilled = useRef(start.prefilled === true);
  const keepPostStep = () => {
    if (!unlockBridge?.owner) return;
    prefilled.current = true;
    onPrefilled?.();
    // The new withdrawal a sign-in came back for is kept already.
    if (start.unlock && start.unlock.payment == null) return;
    withdrawalDrafts.save(unlockBridge.owner, start.unlock ? { unlock: start.unlock.payment } : { to: recipient.withdraw, amount: sats });
  };
  useEffect(() => {
    if (!unlockedSend) return;
    setUnlockedSend(false);
    if (mode === "pad") confirm(true);
  }, [unlockedSend]);

  // A released pointer or keyboard hold belongs to the terms it began on.
  // Include every payee because their disclosure decisions resolve independently.
  // Include the handle routes and amounts for tips, whether alone or listed.
  const tipTerms = mode === "amount" && giftKind === "tip" ? [tipTo ? reads.current : null, sats, present, replaced, reading] : null;
  const slideTerms = JSON.stringify([confirmation, mode, feeCap, tipTerms, ...standing.map(p => [
    p.address, p.amount, attributionOf(p)?.contact, told(p), carries(p),
  ]), ...(mode === "list" ? tips.map((t) => [t.handle, t.route, t.address, t.user_id, t.key, t.amount]) : [])]);
  const slide = useMemo(() => ({}), [slideTerms]);
  control.current = slide;
  // What a slide confirms, checked and frozen as the review shows it:
  // `{ payment, list?, intents? }`, the payment to hand over and, for a
  // payment to a request, the entries whose intents it keeps once handed
  // over; null, with the reason shown, where it cannot be made. Nothing is
  // kept, reserved or asked of the wallet here.
  const slidPayment = (unlocked = false) => {
    if (mode === "list") return listPayment();
    if (!ready()) return null;
    if (recipient.withdraw) {
      // A bridge with a post gate takes one token with each withdrawal, and
      // so may the Lightning payout service (`payout.bridge`); with none
      // kept, the post or sign-in that earns them comes first.
      if (!unlocked && unlockBridge?.gate && !withdrawalTokens.left(unlockBridge.owner, unlockBridge.gate, { lightning: unlockLightning })) {
        go("unlock");
        awaitingPost.current = {};
        return null;
      }
      return { payment: recipient.lightning ? lightningPayment() : withdrawal() };
    }
    // The pad slid for is the one shown: ready() found it decided.
    const entry = { ...payments[at], address, amount: sats, recipient, tell, attach, shown: termsShown({ address, recipient, listed: payments[at].listed }) };
    const [reviewed] = slideIntents([entry]) ?? [];
    if (!reviewed) return null;
    // `recipient` (the request as read, and whom the wallet named its
    // payee) goes with it, for Activity to name the payment while it is
    // sent (`sendingRows`); the wallet pays `reviewed` alone.
    return { list: [entry], intents: [reviewed], payment: { address, amount: sats, queued: entry.queued, intent: entry.intent, tell: !!attributionOf(entry) && (tell ?? false), attach: attachChoice(entry), choices: { tell, attach }, reviewed, recipient } };
  };
  // The slide hands over the reviewed payment. A withdrawal may first
  // need a token from the post check.
  const confirm = (unlocked = false) => {
    if (!present || submitting || replaced || (attempt.current && !attempt.current.closed)) return false;
    // Called by a control since replaced: its payee and amount are stale.
    if (control.current !== slide) return false;
    const slid = slidPayment(unlocked === true);
    if (!slid) return false;
    if (slid.list) keepIntents(slid.list, slid.intents);
    return dispatch(slid.payment);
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

  // What its request is: the address it pays (its start and end), then the
  // courier its proof goes to and the payee's message.
  const details = (p) => {
    const request = p.recipient;
    // A withdrawal or a Lightning payment is made on its own, so the
    // bridge and the Lightning payout service are the pad's.
    if (request?.lightning) {
      if (!payout) return "Checking Lightning";
      if (request.lightning.address) {
        const { min, max } = lightningAddressRange(payout, request.lightning);
        return `${formatBtc(min)} to ${formatBtc(max)} plus routing fee`;
      }
      return "Choose a total including routing fee";
    }
    if (request?.withdraw) {
      return bridge
        ? `${formatBtc(bridge.min_value)}${bridge.max_value != null ? ` to ${formatBtc(bridge.max_value)}` : " or more"}, less the network fee`
        : "Checking the bridge";
    }
    if (!request?.address) return "";
    const via = request.courier ? hostOf(request.courier) : "No courier";
    return [via, request.memo && `“${request.memo}”`].filter(Boolean).join(" · ");
  };

  // A Bitcoin withdrawal's estimated network fee and what the address then
  // receives, for the amount on the pad; "" where the bridge names no fee.
  const onchainFee = onchainTo ? withdrawalFee(bridge, onchainType, sats, formatBtc) : "";

  // A withdrawal is made on its own: nothing to add beside it.
  const withdrawing = !!recipient?.withdraw;

  // A request or list typed or corrected: in the contacts card in place of
  // the list.
  const typedForm = (
    <form
      onSubmit={(event) => {
        event.preventDefault();
        if (!typed.trim()) {
          setTyping(false);
          setRecipientError("Enter a payment request");
        } else {
          submitRequests(typed, { editingList: listErrors !== null });
        }
      }}
      className="flex flex-col gap-2"
    >
      {recipientError && <p role="alert" className="text-center text-[12px] text-red-600 dark:text-red-400">{recipientError}</p>}
      {reuseChoice}
      {bridgeRetryChoice}
      {listErrors?.length > 0 && (
        <ul id="send-list-errors" role="alert" className="text-center max-h-24 overflow-y-auto text-[12px] text-red-600 dark:text-red-400">
          {listErrors.map(({ entry, message }) => <li key={entry}>{`Entry ${entry}: ${message}`}</li>)}
        </ul>
      )}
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
                <Icon path={CLOSE_ICON} className="size-[12px]" />
              </button>
            </li>
          ))}
        </ul>
      )}
      <textarea
        ref={typedField}
        aria-label={wallet.withdrawals.available || wallet.lightning.available ? "Request or address" : NAMES ? "Request or @handle" : "Payment request"}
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
        className="w-full resize-none rounded-[10px] border-2 border-black bg-white px-3 py-2 text-[13px] outline-none dark:border-white dark:bg-black"
      />
      <p id="send-list-help" className="text-[12px]">For multiple recipients, type a comma or a new line after each payment request.</p>
      <PressDepth type="submit" disabled={reading} wrapperClassName="self-end">
        Done
      </PressDepth>
    </form>
  );

  const fixedScan = !!(recipient?.scanned && requested);
  const padAttribution = attributionOf({ recipient, listed: payments[at]?.listed });
  const sharingControls = (
    <>
      {!deciding && padAttribution && (
        // A long name is cut short, so the Attach switch and the row's
        // other controls stay in view.
        <Switch fit on={tell ?? false} onClick={() => setTell(!(tell ?? false))} label={`Tell ${padAttribution.name} it was me`}>
          <span className="flex min-w-0 gap-1 whitespace-nowrap">
            <span className="shrink-0">Tell</span>
            <span className="truncate">{padAttribution.name}</span>
            <span className="shrink-0">it was me</span>
          </span>
        </Switch>
      )}
      {!deciding && attachable({ address, recipient, listed: payments[at]?.listed }) && (
        <Switch fit on={attach ?? shareCard === true} onClick={() => setAttach(!(attach ?? shareCard === true))} label="Attach my contact card">
          <span className="truncate">Attach my contact card</span>
        </Switch>
      )}
    </>
  );
  // A Lightning payment's total keeps the three lines of the routing fee's
  // answer while it is asked again for each amount typed, so the pad above
  // it does not move as the answer arrives.
  const paymentTotal = recipient?.lightning ? (
    <div className="min-h-[calc(3lh+0.5rem)] px-2 py-1 text-[13px]" aria-live="polite">
      {feeCap != null && recipientSats > 0 ? (
        <><dl className="grid grid-cols-[1fr_auto] gap-x-3">
          <dt>Recipient gets</dt><dd className="text-right">{formatBtc(recipientSats)}</dd>
          <dt>Routing fee cap</dt><dd className="text-right">{formatBtc(feeCap)}</dd>
          <dt className="font-semibold">Max debit</dt><dd className="text-right font-semibold">{formatBtc(maxDebit)}</dd>
        </dl>{exceeds(maxDebit) && <p>Max debit exceeds your balance</p>}</>
      ) : quote?.final ? (
        <p>{quote.error}</p>
      ) : quote?.error ? (
        <button type="button" onClick={() => setQuoteAttempt(n => n + 1)}>{quote.error} · Retry</button>
      ) : sats > 0 ? (feeCap != null ? "Amount must cover the routing fee" : "Checking routing fee…") : "Enter an amount to estimate the fee"}
    </div>
  ) : <div className="flex justify-between px-2 py-1 font-semibold"><span>Total</span><span>{formatBtc(mode === "list" ? listTotal : sats)}</span></div>;
  const sendSlider = (
    <SlideToConfirm
      key={slideTerms}
      disabled={submitting || replaced || reading || deciding || (mode === "list" && !!listRefusal()) || Boolean(quoteTo && (feeCap == null || recipientSats <= 0 || exceeds(maxDebit)))}
      onConfirm={confirm}
      label={mode === "list" && payments.length + tips.length > 1 ? `Slide to send ${payments.length + tips.length} payments` : recipient?.withdraw ? "Slide to withdraw" : "Slide to send"}
      confirmedLabel="Sending"
    />
  );
  const paymentError = (
    <CardMessage
      message={
        (mode === "pad" || mode === "list") && sendError
          ? {
              key: sendError,
              text: sentence(sendError),
              error: true,
              action: queueOffer?.error === sendError ? { label: "Queue it", onClick: () => { queueOffer.run(); setQueued(true); onDone(); } } : null,
              onDismiss: () => setSendError(""),
            }
          : null
      }
    />
  );

  // The payments listed, in Activity's frame.
  const paymentList = (
    <div inert={submitting || undefined} className="flex h-full flex-col overflow-hidden">
      <div className="flex min-h-0 flex-1 flex-col">
        <div className="no-scrollbar min-w-0 flex-1 overflow-y-auto">
        {paymentError}
        {/* The payee is a row as Activity's: a tap opens Edit, which
            gives the pad back, and Remove. */}
        <ul className="relative">
          <AnimatePresence initial={false}>
            {listed.map((p) => (
              <HistoryRow
                key={p.id}
                title={label(p)}
                meta={details(p)}
                label={`Payment to ${label(p)}`}
                open={openPayee === p.id}
                onToggle={() => setOpenPayee((now) => (now === p.id ? null : p.id))}
                right={<AmountField amount={amount} price={price} compact current notice={false} label={`Amount for ${label(p)}`} />}
                sideActions={
                  <>
                    <BarAction icon={EDIT_ICON} label="Edit" name={`Change the payment to ${label(p)}`} onClick={() => setOpenPayee(null)} />
                    <BarAction icon={DELETE_ICON} label="Delete" name={`Remove the payment to ${label(p)}`} onClick={() => { setOpenPayee(null); drop(); }} />
                  </>
                }
              />
            ))}
          </AnimatePresence>
        </ul>
        </div>
      </div>
    </div>
  );

  const hasFoot = mode === "scan";
  useLayoutEffect(() => { onFoot?.(hasFoot); }, [hasFoot, onFoot]);
  // Leaving the post step: back to the review, or out of Send when the
  // step is all Send opened for.
  const leaveUnlock = () => {
    if (prefilled.current) withdrawalDrafts.clear(unlockBridge?.owner);
    if (start.unlock) { cancelRead(); onDone(); }
    else go("pad");
  };
  useLayoutEffect(() => {
    if (!closeRef || !present) return;
    const back = mode === "amount" ? leaveGift
      : mode === "scan" ? () => go(scanFrom.current)
      : mode === "link" ? () => go("to")
      : mode === "leaving" ? leaveWarning
      : mode === "many" ? leaveMany
      : mode === "list" && !submitting ? () => backToMany()
      : mode === "pad" && !submitting ? abort
      : mode === "to" && typing ? () => setTyping(false)
      : null;
    closeRef.current = back;
    return () => { if (closeRef.current === back) closeRef.current = null; };
  });
  // The steps back each step stands for in the browser's history
  // (screen-history.js): as many as presses of × (the frame's, or Send's
  // own where it has none) before × leaves Send. A payment submitting on
  // its review stands for none where the frame's × leaves Send then.
  const stepsBack = (step) => step === "to" ? (typing ? 1 : 0)
    : step === "scan" ? 1 + stepsBack(scanFrom.current === "scan" ? "to" : scanFrom.current)
    : step === "list" ? (closeRef && submitting ? 0 : 2)
    : step === "pad" ? (closeRef && submitting ? 0 : 1)
    : step === "unlock" ? (closeRef ? 0 : start.unlock ? 1 : 1 + stepsBack("pad"))
    : 1;
  useBackSteps(present && stepsBack(mode));

  // Filter the same contacts and X handles as Send to.
  // With batch tipping, offer a new typed `@handle` in the same list.
  const manyFilter = manyText.trim().toLowerCase();
  const manyHandles = canBatchTips ? knownHandles : [];
  const manyOptions = [
    ...contacts.map(contactChip).filter((chip) => chip.label.toLowerCase().includes(manyFilter)),
    ...manyHandles.filter((handle) => handle.includes(manyFilter.replace(/^@/, ""))).map(handleChipOf),
    ...(typedManyHandle && !manyHandles.includes(typedManyHandle) ? [handleChipOf(typedManyHandle)] : []),
  ].sort((a, b) => a.label.replace(/^@/, "").localeCompare(b.label.replace(/^@/, ""), undefined, { sensitivity: "base" }));

  // Send to's list picks a recipient for review. The request editor takes
  // the list's place when open.
  const contactRows = (cover = null) => (
    <ContactRows contacts={contactMatches}
      allContacts={contacts} introductions={[]} sent={book.sent}
      empty={!filter && !contacts.length && !knownHandles.length}
      onPanel={closeTyped} actions={actions}
      onPick={c => resolve(c.card)}
      handles={handleMatches.map((handle) => ({ handle, shown: displayHandle(handle) }))}
      onTip={NAMES ? (handle) => resolve(`@${handle}`) : undefined}
      pickingDisabled={reading || replaced}
      cover={cover} />
  );

  // The rail of the withdrawal on the pad, if it is one.
  const leavingRail = recipient?.withdraw ? (recipient.lightning ? "lightning" : "bitcoin") : null;
  // Give recipient selection and the gift QR the balance header's room.
  const full = mode === "to" || mode === "many" || mode === "link" || mode === "leaving";
  const needsAmount = mode === "amount" && giftKind === "link" && sendError === SEND_AMOUNT_REQUIRED;
  useLayoutEffect(() => { onFull?.(full); }, [onFull, full]);
  // A withdrawal's review, whose notes and slide are the most, has the
  // header give up as much of its room as they need to show in full (a
  // scanned invoice's card, its details scrolling, too).
  const reviewPane = useRef(null);
  useYieldingTop(reviewPane, mode === "pad" && !!recipient?.withdraw);
  // A review's header shows what it sends, with the balance under it: the
  // amount typed for one payment, a withdrawal, a tip or a gift link, the
  // total of a list.
  const reviewing = !full && (mode === "pad" || mode === "list" || mode === "amount");
  const toSend = mode === "list" ? listTotal : sats;
  // Typed in dollars (Gift link's switch), the figure is what is typed,
  // with its ₿ under it.
  const typedUsd = mode !== "list" && amount.inUsd;
  const top =
    mode !== "unlock" ? (
      reviewing ? (
        // Its three lines kept within the header's own box, above the review.
        // Gift link's amount is this header alone, so it is what shakes
        // when a key is refused (`amount.scope`); the other reviews shake
        // their own amount line.
        <Fade instantExit key="amount" className="wallet-sending-balance absolute inset-0">
          <Balance ref={mode === "amount" && giftKind === "link" ? amount.scope : undefined} balance={toSend} label={typedUsd ? "Amount to send in $" : "Amount to send in ₿"} arrow={false}
            text={typedUsd ? formatDollarInput(amount.amountStr) : undefined}
            usd={typedUsd ? formatBtc(toSend) : formatUsd(toSend, price)}
            sub={balance === null ? null : `of ${formatBtc(balance)} available`} />
        </Fade>
      ) : (
        // Placed as Request's is, so the balance sits as far under "Send" as
        // it does under "Request".
        <Fade instantExit key="balance" className="wallet-titled-balance absolute inset-x-0 top-0">
          <Balance balance={balance} usd={formatUsd(balance, price)} />
        </Fade>
      )
    ) : (
      // Above the body: on a short screen the steps reach past the
      // header's box.
      <Fade instantExit key={mode} className="absolute inset-0 z-10 grid place-items-center pb-4">
        <Steps
          items={start.signIn || unlockBridge?.gate?.signin
            ? ["Choose an account below", "Sign in and come back here", start.unlock?.payment != null ? "Your waiting withdrawal is claimed" : "Slide again to withdraw"]
            : ["Post on X with your code in it", "Paste the post's link below", start.unlock ? "Your waiting withdrawal is claimed" : "Your withdrawal goes out"]}
        />
        {!closeRef && <span className="absolute right-0 top-0"><FlatClose label="Close" onClick={leaveUnlock} /></span>}
      </Fade>
    );

  return (
    <>
      {inActivity && mode === "unlock" && <div className="relative h-24 shrink-0">{top}</div>}
      {!inActivity && header &&
        createPortal(
          <AnimatePresence initial={false}>
            {top}
          </AnimatePresence>,
          header,
        )}
      {foot &&
        createPortal(
          <AnimatePresence initial={false} mode="popLayout">
            {mode === "scan" && (
              <Fade instantExit as="span" key={mode} className="flex w-full items-center justify-between gap-1">
                <CardAction><span className="ml-auto"><TextAction icon={EDIT_ICON} onClick={openEditor}>Enter payment request</TextAction></span></CardAction>
              </Fade>
            )}
          </AnimatePresence>,
          foot,
        )}
      <AnimatePresence initial={false} mode="popLayout">
        {mode === "amount" && giftKind === "tip" && (
          <Fade instantExit key="tip" className="flex min-h-0 flex-1 flex-col">
            <TipReview
              fieldRef={tipField}
              typed={tipTyped}
              onType={typeTip}
              tipped={tipped}
              profiles={profiles}
              reading={reading}
              error={tipError}
              to={tipTo}
              keyChanged={keyChanged}
              onCheck={readTipForReview}
              onFund={() => control.current === slide && tipRoute(tipTo, sats)}
              slideKey={slideTerms}
              onCheckNewWallet={checkNewWallet}
              sending={submitting}
              blocked={replaced}
              amount={amount}
              price={price}
              total={paymentTotal}
              sendError={sendError}
              keypadLocked={tipLocked}
              onAmount={(text) => {
                if (submitting || tipLocked) return;
                setSendError("");
                amount.enter(text);
              }}
              close={!closeRef && <FlatClose label="Close tip" disabled={submitting} onClick={leaveGift} />}
            />
          </Fade>
        )}
        {mode === "amount" && giftKind === "link" && (
          <Fade instantExit key="amount" className="flex min-h-0 flex-1 flex-col">
            {!needsAmount && <CardError message={sendError} />}
            <AmountCard
              close={closeGift}
              locked={giftFunding || submitting}
              actionsRef={giftActions}
              confirmation={giftReview && (
                <SlideToConfirm key={giftReview.amount} onConfirm={makeGift} disabled={replaced || giftFunding || !giftReview.amount} label="Slide to fund gift" confirmedLabel="Funding" className="wallet-card-action w-full" />
              )}
              heading={<>
              {/* The amount is the header's; the card keeps its title, the
                  currency switch for typing it and the keypad. */}
              <div className="wallet-send-amount flex min-h-10 shrink-0 items-center gap-2">
                <div className="relative min-w-0 flex-1">
                  {/* What the slide makes, said as the funded gift's card
                      says it; an amount asked for, or a key the balance
                      does not cover, is said in its place, so nothing
                      under it moves. */}
                  <h2 className={`text-[12px] leading-tight ${needsAmount || amount.hit ? "invisible" : ""}`}>Fund a gift link. Anyone with it can claim the gift.</h2>
                  {(needsAmount || amount.hit) && (
                    <p className="absolute inset-0 flex items-center text-[12px] leading-tight">
                      {needsAmount ? <span role="alert" className="text-red-600 dark:text-red-400">{sendError}</span> : <Notice>{amount.refusal}</Notice>}
                    </p>
                  )}
                </div>
                {/* ₿ or $; its room kept, hidden, until there is a price. */}
                <CurrencyToggle amount={amount} className={`shrink-0 ${price ? "" : "invisible"}`} />
              </div>
              <div className="wallet-keypad-slot">
                <NumberPad amount={amount} onChange={text => {
                  if (activeGiftReview.current?.funding || submitting) return;
                  setSendError("");
                  const next = amount.enter(text);
                  // A new amount renews the slide. A drag begun on the
                  // earlier amount can no longer fund the gift.
                  if (next !== undefined && giftReview) {
                    const review = { amount: next };
                    activeGiftReview.current = review;
                    setGiftReview(review);
                  }
                }} />
              </div></>}
            />
          </Fade>
        )}
        {mode === "to" && (
          <Fade instantExit key="to" className="relative flex min-h-0 flex-1 flex-col">
            <div className="shrink-0">
            <AnimatePresence initial={false}>
              {!typing && (recipientError || sendError) && (
                // The text keeps most of the row: a choice it comes with
                // (another address) wraps under it.
                <Collapse key={recipientError || sendError}>
                  <div className="mb-2 flex flex-wrap items-center gap-x-2 px-2">
                    <p role="alert" className="text-center min-w-[60%] flex-1 text-[12px] text-red-600 dark:text-red-400">{sentence(recipientError || sendError)}</p>
                    {reuseChoice}
                    {bridgeRetryChoice}
                    <PressDepth depth={0} aria-label="Dismiss" onClick={() => { setRecipientError(""); setSendError(""); }} className="h-8! w-8! shrink-0 border-0! px-0!">
                      <Icon path={CLOSE_ICON} className="size-[12px]" />
                    </PressDepth>
                  </div>
                </Collapse>
              )}
            </AnimatePresence>
            </div>
            <BoxFrame flat view="contacts">
              {!typing && (
                <>
                  {/* One field for a contact's name, an X handle, an
                      address or a request, and the scanner at its end. */}
                  <div className="wallet-card-input shrink-0 border-b border-black px-2 dark:border-white">
                    {/* A bordered box, its outline doubled while typed in. */}
                    <div className="flex items-center gap-1 rounded-lg border border-black pl-3 pr-1 focus-within:shadow-[inset_0_0_0_1px_currentColor] dark:border-white">
                    <input
                      type="text"
                      aria-label="Contact, X @handle or address"
                      placeholder="Contact, X @handle or address"
                      autoCapitalize="none" autoComplete="off" spellCheck={false} enterKeyHint="go"
                      value={query}
                      onChange={(event) => {
                        setQuery(event.target.value);
                        setRecipientError("");
                        setSendError("");
                      }}
                      onKeyDown={(event) => {
                        if (event.key !== "Enter" || event.nativeEvent.isComposing) return;
                        event.preventDefault();
                        enterTyped();
                      }}
                      className="h-11 min-w-0 flex-1 bg-transparent text-base outline-none"
                    />
                    <PressDepth depth={0} aria-label="Scan" onClick={() => go("scan")} className="h-10! w-10! shrink-0 border-0! px-0!">
                      <Icon path={SCAN_ICON} className="size-[22px]" />
                    </PressDepth>
                    </div>
                  </div>
                  {/* Often read within a frame: it opens rather than flashing. */}
                  <AnimatePresence initial={false}>
                    {reading && <Collapse key="reading"><p role="status" className="px-3 py-1 text-[12px]"><ReadingRequest /></p></Collapse>}
                  </AnimatePresence>
                  {!filter && (
                    <SendShortcuts rowRef={onboardRow} recents={recents} contacts={contacts} profiles={profiles}
                      onOnboard={openGift} onPick={resolve} reading={reading} replaced={replaced} />
                  )}
                </>
              )}
              {!typing && shownTyped && (
                <div className="shrink-0 border-b border-black dark:border-white">
                  <SendOption icon={shownTyped.icon} description={shownTyped.meta} onClick={() => resolve(shownTyped.text)} disabled={reading || replaced}>
                    <span className="block truncate">{shownTyped.title}</span>
                  </SendOption>
                </div>
              )}
              {(typing || !shownTyped || hasMatches) && contactRows(typing ? typedForm : null)}
              {!typing && !filter && (
                <div className="shrink-0 border-t border-black/15 dark:border-white/20">
                  <SendOption icon={SPLIT_ICON} onClick={openMany} disabled={replaced}>
                    Send to multiple recipients
                  </SendOption>
                </div>
              )}
            </BoxFrame>
          </Fade>
        )}
        {mode === "many" && (
          <Fade instantExit key="many" className="flex min-h-0 flex-1 flex-col overflow-hidden">
            <BoxFrame flat view="many">
              <ManyRecipients
                kinds={MANY_KINDS}
                kind={manyKind}
                handles={canBatchTips}
                onKind={switchMany}
                close={!closeRef && <FlatClose label="Close multiple recipients" onClick={leaveMany} />}
                fieldRef={manyField}
                chips={chips}
                trailing={manyTrailing}
                text={manyText}
                onText={typeMany}
                onEnter={enterMany}
                onRemove={removeChip}
                errors={manyErrors}
                pending={manyPending > 0}
                tooMany={tooManyHandles}
                options={manyOptions}
                noContacts={!contacts.length && !manyHandles.length}
                chosen={chipChosen}
                onToggle={toggleChip}
                disabled={replaced}
                onContinue={continueMany}
                savedTipList={savedTipList && !!onTipList && <TextAction onClick={onTipList}>Open tip list</TextAction>}
              />
            </BoxFrame>
          </Fade>
        )}
        {mode === "list" && (
          <Fade instantExit key="list" className="send-review wallet-multisend-review flex min-h-0 flex-1 flex-col gap-1 overflow-hidden">
            <BoxFrame flat view="list">
              <div data-wallet-keyboard-pane inert={submitting || undefined} className="flex min-h-0 flex-1 flex-col">
                {!closeRef && (
                  <div className="flex shrink-0 justify-end px-2 pt-1">
                    <FlatClose label="Back to recipients" onClick={() => backToMany()} />
                  </div>
                )}
                {paymentError}
                {/* Every payee, each with its own amount box: the payments
                    first, then the handles, tipped after them. */}
                <ul aria-label="Payees" data-wallet-keyboard-list className="no-scrollbar min-h-0 flex-1 divide-y divide-black overflow-y-auto overscroll-y-contain dark:divide-white">
                  {[...payments, ...tips].map((row) => {
                    const name = row.handle ? `@${displayHandle(row.handle)}` : label(row);
                    const fixed = !row.handle && Number(row.recipient?.amount) > 0;
                    const meta = row.handle
                      ? [row.name, row.route !== "escrow" ? "Tip on X · Direct" : "Tip on X · Claimable"].filter(Boolean).join(" · ")
                      : details(row);
                    const sub = price ? formatUsd(row.amount, price) : null;
                    return (
                      <li key={rowKey(row)} className="grid grid-cols-[minmax(0,1fr)_auto_auto] items-center gap-x-2 px-3 py-2">
                        <div className="min-w-0">
                          <p className="truncate text-[14px] font-medium">{name}</p>
                          {meta && <p className="truncate text-xs">{meta}</p>}
                        </div>
                        {fixed
                          ? <output aria-label={`Amount for ${name}`} className="shrink-0 text-right tabular-nums">{formatBtc(row.amount)}</output>
                          : <AmountBox label={`Amount for ${name}`} text={boxText(row)} sub={sub}
                              onChange={(text) => typeRowAmount(row, text)} />}
                        <FlatClose escape={false} label={row.handle ? `Remove the tip to ${name}` : `Remove the payment to ${name}`} onClick={() => dropListed(rowKey(row))} />
                        {row.route === "escrow" && (
                          <p className="col-span-full pt-1 text-xs leading-snug">Held in escrow. You can take it back from Activity until it’s claimed.</p>
                        )}
                      </li>
                    );
                  })}
                </ul>
              </div>
            </BoxFrame>
            <div className="flex shrink-0 flex-col gap-1" inert={submitting || undefined}>
              {/* One switch for every contact that can be told, and one for
                  every payee that can take a card; handles and addresses
                  are never told. */}
              <div data-wallet-keyboard-secondary className="flex flex-wrap items-center gap-2">
                {!deciding && payments.some(attributionOf) && (
                  <Switch fit on={manyTell} onClick={() => setManyTell(!manyTell)} label="Tell recipients it was me">
                    <span className="truncate">Tell recipients it was me</span>
                  </Switch>
                )}
                {!deciding && payments.some(attachable) && (
                  <Switch fit on={manyAttach ?? shareCard === true} onClick={() => setManyAttach(!(manyAttach ?? shareCard === true))} label="Attach my contact card">
                    <span className="truncate">Attach my contact card</span>
                  </Switch>
                )}
              </div>
              {reading && <p role="status"><ReadingRequest /></p>}
              {/* Why the slide is held, once there is more than an amount
                  still to type. */}
              {(status || (listRefusal() !== "Choose an amount for each payment" && listRefusal())) && (
                <p className="px-2 text-center text-xs"><Notice>{status || listRefusal()}</Notice></p>
              )}
            </div>
            <div className="send-review-confirmation shrink-0 px-1" inert={submitting || undefined}>
              {paymentTotal}
              {sendSlider}
            </div>
          </Fade>
        )}
        {mode === "scan" && (
          <Fade instantExit key={`scan-${scanVisit.current}`} className="flex min-h-0 flex-1 flex-col">
            <Scanner entryPoint="send" close={!closeRef && <FlatClose label="Close scanner" onClick={() => go(scanFrom.current)} />} onResult={(value) => resolve(value, { scanned: true })} instruction="Point the camera at a payment QR" active={present} />
          </Fade>
        )}
        {mode === "link" && (
          <Fade instantExit key="link" className="flex min-h-0 flex-1 flex-col">
            <GiftQr onClose={closeRef ? undefined : () => go("to")} link={gift.link} amount={gift.amount} claimed={given?.status === "claimed"}
              onTakeBack={given && !replaced && given.owner === sendView?.identity && wallet.givenHere(given) === true
                ? () => onTakeBackGift(given, sendView) : undefined} />
          </Fade>
        )}
        {mode === "unlock" && unlockBridge?.gate && (
          <Fade instantExit key="unlock" className="flex flex-1 flex-col">
            {/* Its checks answer for the attempt it was opened for. */}
            <UnlockWithdrawals bridge={unlockBridge} lightning={unlockLightning} back={start.signIn ?? null} onUnlocked={unlockFor(awaitingPost.current)} onLeaving={keepPostStep} />
          </Fade>
        )}
        {mode === "unlock" && !unlockBridge?.gate && (
          <Fade instantExit key="unlock-loading" className="flex flex-1 flex-col items-center justify-center gap-3">
            {recipientError ? (
              <>
                <p role="alert" className="text-center text-[12px] text-red-600 dark:text-red-400">{recipientError}</p>
                <PressDepth onClick={loadUnlock}>Retry</PressDepth>
              </>
            ) : <p role="status">Checking the bridge</p>}
          </Fade>
        )}
        {mode === "leaving" && leavingRail && (
          <Fade instantExit key="leaving" className="flex min-h-0 flex-1 flex-col">
            <BoxFrame flat view="leaving">
              <div className="no-scrollbar flex min-h-0 flex-1 flex-col gap-3 overflow-y-auto p-3">
                <div className="flex items-start justify-between gap-2">
                  <h2 className="text-xl font-bold">You’re leaving the private pool</h2>
                  {!closeRef && <FlatClose label="Close" onClick={leaveWarning} />}
                </div>
                <p className="text-sm leading-snug">{PRIVACY[leavingRail]}</p>
                <p className="text-sm leading-snug">{`${RAILS[leavingRail].takes}. ${RAILS[leavingRail].fee}.`}</p>
                <p className="break-words text-xs">{label(standing[at])}</p>
              </div>
              <div className="flex shrink-0 items-center justify-end gap-2 border-t border-current p-2">
                <PressDepth onClick={() => move("pad")}>Continue</PressDepth>
              </div>
            </BoxFrame>
          </Fade>
        )}
        {mode === "pad" && fixedScan && (
          <Fade instantExit key="fixed-review" ref={reviewPane} className="flex min-h-0 flex-1 flex-col">
            <BoxFrame flat view="fixed-review">
              <div className="send-review-notes min-h-0 flex-1 overflow-y-auto p-3" inert={submitting || undefined}>
                {paymentError}
                {recipient?.withdraw && !warned && <WithdrawalPrivacy rail={recipient.lightning ? "lightning" : "bitcoin"} />}
                <div className="flex items-start justify-between gap-2">
                  <div className="min-w-0">
                    <p className="text-xs">Recipient</p>
                    <details>
                      <summary className="cursor-pointer break-words font-semibold">{label(standing[at])}</summary>
                      <div className="flex flex-wrap items-center gap-2 py-1">{sharingControls}</div>
                    </details>
                    {told(standing[at]) && <p className="text-xs">Tell {attributionOf(standing[at]).name} it was me</p>}
                    {carries(standing[at]) && <p className="text-xs">My contact card is attached</p>}
                    <p className="break-words text-xs">{details(standing[at])}</p>
                  </div>
                  {!closeRef && <FlatClose label="Cancel the payment" onClick={abort} />}
                </div>
                <div className="mt-3 border-t border-current pt-3">
                  <AmountLine amount={amount} price={price} large sub={status ? <Notice>{status}</Notice> : amount.inUsd ? formatBtc(sats) : formatUsd(sats, price)} />
                </div>
              </div>
              <div className="shrink-0 border-t border-current p-2" inert={submitting || undefined}>
                {paymentTotal}
                {sendSlider}
              </div>
            </BoxFrame>
          </Fade>
        )}
        {mode === "pad" && !fixedScan && (
          <Fade instantExit key="pad" ref={reviewPane} className="send-review no-scrollbar flex min-h-0 flex-1 flex-col gap-1 overflow-x-hidden overflow-y-auto">
            <div className="send-review-receivers min-h-[100px] flex-1">{paymentList}</div>
            {recipient?.withdraw && !warned && <WithdrawalPrivacy rail={recipient.lightning ? "lightning" : "bitcoin"} />}
            {reading && <p role="status"><ReadingRequest /></p>}
            {/* The pad shrinks to its floor first; then the notes scroll under
                the switches (and the review's own × where Send has no
                frame), which stay in view. */}
            <div className="flex min-h-8 flex-col" inert={submitting || undefined}>
              <div className="flex min-h-8 shrink-0 items-center gap-2">
                {sharingControls}
                {/* The pad's refusal, over the pad: the payee's row is too
                    short for it, and here no key moves under the finger. */}
                {amount.hit && <span className="shrink-0 text-xs"><Notice>{amount.refusal}</Notice></span>}
                {/* Where Send has no frame × (opened in Activity), the review's
                    own × drops every payment kept and goes back to choosing
                    a payee. */}
                <div className="ml-auto shrink-0">
                  {!closeRef && <FlatClose label="Cancel the payment" onClick={abort} />}
                </div>
              </div>
              <div className="send-review-notes no-scrollbar min-h-0 overflow-y-auto">
              {/* What a Lightning address's service says the payment is
                  for, in full: the slide confirms it, and the Lightning payout service
                  checks each invoice it fetches against these details. */}
              {recipient?.lightning?.address && recipient.lightning.description && (
                <p aria-label="Payment description" className="mb-2 max-h-[4.5em] overflow-y-auto whitespace-pre-wrap break-words text-[12px] leading-snug">
                  “{recipient.lightning.description}”
                </p>
              )}
              {recipient?.withdraw && <p className="pb-2 text-[12px]">From a demo pool, while it lasts</p>}
              {/* A Bitcoin payout pays the address the amount less its
                  network fee, as the bridge estimates it for the address's
                  type. Its line is kept while the bridge is asked, so the
                  pad does not move when the fee arrives. */}
              {onchainTo && <p className="pb-2 text-[12px]">{onchainFee || " "}</p>}
              {recipient?.lightning && <p className="pb-2 text-[12px] leading-snug">Paid within seconds. If Lightning fails, your coins come back automatically{payout?.bridge ? ", and you can try again, over Lightning only" : ""}.</p>}
              {status && <Notice>{status}</Notice>}
              </div>
            </div>
            {requested === null && !reading && (
              <div className="wallet-keypad-slot send-review-keypad" inert={submitting || undefined}>
                <NumberPad amount={amount} onChange={text => { setStatus(""); amount.enter(text); }} />
              </div>
            )}
            <div className={`shrink-0 px-1 ${recipient?.lightning ? "" : "send-review-confirmation"}`} inert={submitting || undefined}>
              {paymentTotal}
              {sendSlider}
            </div>
          </Fade>
        )}
      </AnimatePresence>
    </>
  );
}

// Send to multiple recipients' tabs, one kind of recipient each.
const MANY_KINDS = [{ value: "contacts", label: "Contacts" }, { value: "paste", label: "Addresses" }];

// An entry refused on Send to multiple recipients, as its error names it.
const shownEntry = (value) => (value.length > 24 ? shortAddress(value) : value);

// Send to multiple recipients (SendFlow's `many`): the tabs (`kinds`, the
// one open `kind`), with the page's own close where Send has no frame ×
// (`close`), then a box holding the chips collected, each with × to drop
// it, and after them the text typed (`text`). On Contacts the text filters
// the rows listed under the box (`options`: the contacts and, with
// `handles`, X handles, an `@handle` typed among them), a tap on one
// choosing it or, once chosen (marked), dropping it; Enter adds an
// `@handle` typed (`onEnter`). On Addresses it is the request being
// entered, finished by a line break, a space, a comma, Enter, a paste or
// leaving the box (`onText`'s second argument). What could not be added or
// continued with (`errors`) shows under the box. Backspace in the empty
// box drops the last chip. A tip list saved and not sent yet is offered
// above the foot (`savedTipList`, its Open tip list). Continue with N, at
// the foot, is for the N chips, and on Addresses the entry left in the box
// (`trailing`), which it reads first: offered once there is one, while nothing
// is being read (`pending`) and while the handles are no more than a tip
// list takes (`tooMany`).
function ManyRecipients({ kinds, kind, handles, onKind, close, fieldRef, chips, trailing = 0, text, onText, onEnter, onRemove, errors, pending, tooMany, options, noContacts, chosen, onToggle, disabled, onContinue, savedTipList }) {
  const typed = kind !== "contacts";
  const placeholder = typed ? "Address or payment request" : handles ? "Contact or X @handle" : "Find a contact";
  const fieldLabel = typed ? "Addresses or payment requests" : handles ? placeholder : "Contacts to pay";
  const handleCount = chips.filter((chip) => chip.handle).length;
  return (
    <div data-wallet-keyboard-pane className="flex min-h-0 flex-1 flex-col">
      {/* Contacts and Addresses as Activity's quiet tabs, spaced as Add
          contact's: a little way under the title (`wallet-many-kinds`). */}
      <div className="wallet-many-kinds flex shrink-0 items-center gap-1 px-3 pb-2">
        <div className="min-w-0 flex-1">
          <ActivityTabs label="Recipient kind" options={kinds} value={kind} onChange={onKind} />
        </div>
        {close}
      </div>
      <div
        className="no-scrollbar flex max-h-28 shrink-0 flex-wrap items-center gap-1 overflow-y-auto border-y border-black px-3 py-1.5 dark:border-white"
        onClick={(event) => { if (event.target === event.currentTarget) fieldRef.current?.focus({ preventScroll: true }); }}
      >
        {chips.length > 0 && (
          <ul aria-label="Recipients chosen" data-wallet-keyboard-secondary className="contents">
            {chips.map((chip) => (
              <li key={chip.key} className="flex max-w-full items-center gap-1 rounded-full border border-black py-0.5 pl-2.5 pr-1 text-[12px] dark:border-white">
                <span className="max-w-[12rem] truncate">{chip.label}</span>
                <button type="button" aria-label={`Remove ${chip.label}`} onClick={() => onRemove(chip.key)} className="grid size-5 shrink-0 place-items-center rounded-full">
                  <Icon path={CLOSE_ICON} className="size-[12px]" />
                </button>
              </li>
            ))}
          </ul>
        )}
        <input
          ref={fieldRef}
          type="text"
          aria-label={fieldLabel}
          placeholder={chips.length ? "" : placeholder}
          autoCapitalize="none" autoComplete="off" spellCheck={false} enterKeyHint={typed ? "enter" : "done"}
          value={text}
          onChange={(event) => onText(event.target.value)}
          onPaste={typed ? (event) => {
            // A pasted list keeps its line breaks, which a one-line box
            // would drop, and its last entry is finished with it.
            const pasted = event.clipboardData?.getData("text");
            if (!pasted) return;
            event.preventDefault();
            onText(text + pasted, true);
          } : undefined}
          onKeyDown={(event) => {
            if (event.nativeEvent.isComposing) return;
            if (event.key === "Enter") {
              event.preventDefault();
              if (typed) onText(text, true);
              else if (!onEnter()) event.currentTarget.blur();
            } else if (event.key === "Backspace" && !text && chips.length) {
              event.preventDefault();
              onRemove(chips.at(-1).key);
            }
          }}
          onBlur={typed ? () => { if (text.trim()) onText(text, true); } : undefined}
          className="h-8 min-w-[5rem] flex-1 bg-transparent text-base outline-none"
        />
      </div>
      {errors.length > 0 && (
        <ul role="alert" className="no-scrollbar max-h-24 shrink-0 overflow-y-auto px-3 pt-2 text-center text-[12px] text-red-600 dark:text-red-400">
          {errors.map(({ value, message }, i) => <li key={`${i}:${value ?? message}`}>{value ? `${shownEntry(value)}: ${message}` : message}</li>)}
        </ul>
      )}
      {tooMany && (
        <p role="alert" className="shrink-0 px-3 pt-2 text-center text-[12px] text-red-600 dark:text-red-400">
          {`A tip list takes up to ${MAX_TIP_RECIPIENTS} handles. Remove ${handleCount - MAX_TIP_RECIPIENTS} to continue.`}
        </p>
      )}
      {/* Read in a moment or in a while: it opens, so the rows move down
          under it rather than jumping. */}
      <AnimatePresence initial={false}>
        {pending && <Collapse key="reading"><p role="status" className="px-3 pt-2 text-center text-[12px]">Reading…</p></Collapse>}
      </AnimatePresence>
      {kind === "contacts" ? (
        <ul aria-label={handles ? "Recipients" : "Contacts"} data-wallet-keyboard-list className="no-scrollbar min-h-0 flex-1 overflow-y-auto overscroll-y-contain">
          {options.map((chip) => {
            const on = chosen(chip);
            return (
              <li key={chip.key} className="border-b border-black last:border-b-0 dark:border-white">
                <button
                  type="button"
                  aria-label={`Choose ${chip.label}`}
                  aria-pressed={on}
                  disabled={disabled}
                  onClick={() => onToggle(chip)}
                  className="wallet-contact-row flex w-full select-none items-center gap-2 px-3.5 py-3 text-left outline-none focus-visible:bg-black/5 active:bg-black/5 dark:focus-visible:bg-white/10 dark:active:bg-white/10"
                  style={{ touchAction: "manipulation", WebkitTapHighlightColor: "transparent" }}
                >
                  <span className="min-w-0 flex-1 truncate text-[14px] font-medium">{chip.label}</span>
                  {chip.handle && (
                    <span aria-hidden="true" className="wallet-x-recipient-mark grid size-5 shrink-0 place-items-center rounded-full border border-current">
                      <XLogo className="size-2.5" />
                    </span>
                  )}
                  <span aria-hidden="true" className={`grid size-5 shrink-0 place-items-center rounded-full border border-black dark:border-white ${on ? "bg-black text-white dark:bg-white dark:text-black" : ""}`}>
                    {on && <Icon path={CHECK_ICON} className="size-[14px]" />}
                  </span>
                </button>
              </li>
            );
          })}
          {!options.length && <li><EmptyState icon={PERSON_ICON}>{noContacts ? "No contacts yet" : handles ? "No matching recipients" : "No contact by that name"}</EmptyState></li>}
        </ul>
      ) : (
        <p className="min-h-0 flex-1 px-3 pt-2 text-center text-[12px]">
          Payment requests or addresses, separated by spaces, commas or new lines. Each gets its own amount next.
        </p>
      )}
      {savedTipList && (
        <div className="flex shrink-0 flex-wrap items-center justify-center gap-x-2 border-t border-black px-3 py-1 text-[12px] dark:border-white">
          <span>A tip list has not been sent yet.</span>
          {savedTipList}
        </div>
      )}
      {/* A press on Continue leaves the box focused: its blur would read the
          entry left in it, holding Continue back until that is read, so
          the tap would be lost; Continue reads it itself. */}
      <div className="flex shrink-0 justify-end border-t border-black p-2 dark:border-white" onMouseDown={(event) => event.preventDefault()}>
        <PressDepth disabled={disabled || !(chips.length + trailing) || pending || tooMany} onClick={onContinue}>{`Continue with ${chips.length + trailing}`}</PressDepth>
      </div>
    </div>
  );
}

// A multisend amount in whole sats, with its approximate dollar value
// below it when a price is available. The line is kept while there is
// none, so the rows under it do not move when the price arrives.
function AmountBox({ label, text, sub, onChange }) {
  return (
    <div className="w-28 shrink-0">
      <div className="flex items-center rounded-lg border border-current px-2 focus-within:shadow-[inset_0_0_0_1px_currentColor]">
        <span aria-hidden="true" className="shrink-0">₿</span>
        <input
          type="text"
          aria-label={label}
          inputMode="numeric"
          autoComplete="off"
          enterKeyHint="done"
          placeholder="0"
          value={text}
          onChange={(event) => onChange(event.target.value)}
          onKeyDown={(event) => { if (event.key === "Enter" && !event.nativeEvent.isComposing) event.currentTarget.blur(); }}
          className="h-9 min-w-0 flex-1 bg-transparent text-right text-base tabular-nums outline-none"
        />
      </div>
      <div className="mt-0.5 text-right text-[11px]">{sub || " "}</div>
    </div>
  );
}

// Use the same recipient, keypad and total layout as Send's contact review.
// Only the handle and the status of its tip route are specific to X.
function TipReview({ fieldRef, typed, onType, tipped, profiles, reading, error, to, keyChanged, onCheck, onFund, slideKey, onCheckNewWallet, sending, blocked, amount, price, total, sendError, keypadLocked, onAmount, close }) {
  const { rows, typed: handle } = tipSuggestions(tipped, profiles, typed, 3);
  const notHandle = String(typed ?? "").trim() !== "" && !handle;
  const chips = !to && !reading && !error && !notHandle ? rows.filter((r) => r.handle !== handle) : [];
  const missing = to?.profile?.state === "missing";
  const unavailable = !handle || reading || sending || blocked || missing;
  const canCheck = !unavailable && !to && !keyChanged;
  const paymentWarning = sendError ? sentence(sendError) : amount.hit ? amount.refusal : "";
  const handleWarning = error || (notHandle ? namesErrorMessage({ namesCode: "handle" }) : missing ? noXAccount(to.tip) : "");
  return (
    <form
      data-wallet-keyboard-pane
      className="send-review no-scrollbar flex min-h-0 flex-1 flex-col gap-1 overflow-x-hidden overflow-y-auto"
      onSubmit={(event) => {
        event.preventDefault();
        if (canCheck) onCheck(handle);
      }}
      onKeyDown={(event) => {
        if (event.repeat && (event.key === "Enter" || event.key === " ")) event.preventDefault();
      }}
    >
      {/* The basis holds the tallest the list gets (the handle's name and
          route under the amount field), so nothing is cut off; it gives way
          only once the pad is down to its floor, and then scrolls. A fixed
          basis, not an auto one: the pad would follow the list's content as
          each lookup answers. */}
      <div data-wallet-keyboard-list className="send-review-receivers no-scrollbar min-h-[56px] flex-[1_1_120px] overflow-y-auto" inert={sending || undefined}>
        <div className="border-b border-black/15 px-3.5 py-3 dark:border-white/20">
          <div className="flex min-w-0 items-start gap-2">
            <TipAvatar src={to?.profile?.picture ?? null} size={32} badge />
            <div className="min-w-0 flex-1">
              <label className="flex min-w-0 cursor-text items-center text-[14px] font-medium focus-within:underline">
                {!typed.trimStart().startsWith("@") && <span aria-hidden="true">@</span>}
                <input
                  ref={fieldRef}
                  aria-label="X handle"
                  value={typed}
                  onChange={(event) => onType(event.target.value)}
                  autoComplete="off"
                  autoCapitalize="off"
                  autoCorrect="off"
                  spellCheck={false}
                  enterKeyHint="go"
                  placeholder="handle"
                  className="min-w-0 flex-1 bg-transparent outline-none placeholder:text-current"
                />
                <Icon path={EDIT_ICON} className="size-3.5 shrink-0 opacity-65" />
              </label>
            </div>
            <div className="shrink-0 [&>div]:w-20 [&>div]:pr-0">
              <AmountField amount={amount} compact current notice={false} sub={formatUsd(amount.sats, price)} />
            </div>
            {close}
          </div>
          {to && !missing && (
            <div className="ml-10 text-[12px] leading-snug">
              {to.profile?.name && <p className="truncate">{to.profile.name}</p>}
              {/* An escrow route: no wallet linked, or a linked wallet with
                  none of its addresses left for this one (`exhausted`). */}
              <p>{to.registered ? (to.tipAddress ? `Their wallet · ${shortAddress(to.tipAddress)}` : "Their wallet · address assigned when you tip") : to.exhausted ? "No address free · held by the tip service until they claim it" : "No linked wallet · held by the tip service"}</p>
            </div>
          )}
          {reading && handle && <p role="status" className="mt-1 text-[12px] leading-snug">Checking @{handle}…</p>}
          {chips.length > 0 && (
            <div className="mt-2 grid grid-cols-3 gap-1">
              {chips.map((r) => (
                <PressDepth
                  key={r.handle}
                  depth={0}
                  aria-label={`Tip ${r.name ? `${r.name}, ` : ""}@${r.shown}`}
                  onClick={() => onCheck(r.handle)}
                  wrapperClassName="min-w-0"
                  className="h-6! w-full justify-start! gap-1! rounded-full! pl-0.5! pr-2! text-[12px]! font-normal!"
                >
                  <TipAvatar src={r.picture && NAMES?.pictureUrl ? NAMES.pictureUrl(r.handle) : null} size={18} />
                  <span className="truncate">@{r.shown}</span>
                </PressDepth>
              ))}
            </div>
          )}
        </div>
      </div>
      {/* Kept, Check handle's height at least, while empty: Check handle
          goes as the check starts and a warning comes with its answer, and
          the pad under them stays put. */}
      <div className="flex min-h-7 min-w-0 shrink-0 flex-col items-start gap-1 px-3.5 text-xs leading-snug wrap-anywhere" inert={sending || undefined}>
        {paymentWarning && <Notice>{paymentWarning}</Notice>}
        {handleWarning && <Notice>{handleWarning}</Notice>}
        {canCheck && <TextAction onClick={() => onCheck(handle)}>Check handle</TextAction>}
        {error && keyChanged && (
          <PressDepth depth={0} onClick={onCheckNewWallet} className="h-6! border-0! px-0! text-[12px]! underline">
            {`Check @${keyChanged.handle}'s new wallet`}
          </PressDepth>
        )}
      </div>
      <div data-wallet-keyboard-secondary className="wallet-keypad-slot send-review-keypad basis-[315px]!" inert={sending || keypadLocked || undefined}>
        <NumberPad amount={amount} onChange={onAmount} />
      </div>
      <div className="send-review-confirmation shrink-0 px-1">
        {total}
        <SlideToConfirm key={slideKey} label="Slide to fund tip" confirmedLabel="Funding"
          disabled={unavailable || !to || !amount.sats} onConfirm={onFund} />
      </div>
    </form>
  );
}

// The post that unlocks withdrawals at a bridge with a post gate: the words
// to post, with this wallet's code, and the post's link back. The bridge
// reads the post through X and answers with tokens only this wallet can
// finish; it is told the post, not where a withdrawal will go.
// `onLeaving`: Post on X or Copy text, after which the user goes to X and
// may come back to a reloaded page; the withdrawal is kept for it then.
// At a gate that asks for a sign-in it is `SignInUnlock` (withdraw-unlock.jsx)
// instead; `back` is how a sign-in came back to this step, if one did.
// `lightning`: what it unlocks can be a Lightning payment.
function UnlockWithdrawals({ back = null, ...step }) {
  return step.bridge.gate.signin ? <SignInStep back={back} {...step} /> : <PostStep {...step} />;
}

function SignInStep({ bridge, lightning, back, onUnlocked, onLeaving }) {
  const { gate, post_code: code, owner, view, payment } = bridge;
  // The post's address is kept as a claimed one's is, with no token yet, so
  // a sign-in after a wait finds it. A write keeps every token's marks.
  const keep = (post, tokens = []) => tokenLock(() => withdrawalTokens.save(owner, gate, post ?? withdrawalTokens.post(owner, gate), tokens));
  return (
    <SignInUnlock
      gate={gate} code={code} l1={wallet.withdrawals.l1} back={back} waiting={payment != null}
      used={accountUsedUp(withdrawalTokens, owner, gate, { lightning })} onlyLightning={() => lightningOnly(withdrawalTokens, owner, gate)} savedPost={withdrawalTokens.post(owner, gate)}
      offered={() => offeredProviders(gate.signin.issuer)}
      explain={(e) => sentence(uiError(e, "Withdrawals could not be unlocked"))}
      onSignIn={(provider, post) => beginWithdrawSignIn({
        gate, provider, post, view, payment, keep, session: sessionStorage, local: localStorage,
        url: () => wallet.withdrawals.signInUrl(view, gate, provider),
        go: (url) => location.assign(url),
      })}
      onUnlock={async (provider, post, pass) => {
        const wanted = needsPost(gate, provider) ? post : null;
        await keep(wanted, await wallet.withdrawals.tokens(view, gate, wanted, payment, pass));
        // A restored wallet knows which of them its withdrawals used.
        await settleWithdrawalTokens(view, gate);
        return withdrawalTokens.left(owner, gate, { lightning }) > 0;
      }}
      onUnlocked={onUnlocked} onLeaving={onLeaving}
    />
  );
}

function PostStep({ bridge, lightning, onUnlocked, onLeaving }) {
  const { gate, post_code: code, owner, view, payment } = bridge;
  const [link, setLink] = useState(() => withdrawalTokens.post(owner, gate) ?? "");
  const { copy, status: copyStatus } = useCopyToClipboard();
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
      if (!withdrawalTokens.left(owner, gate, { lightning })) setError(usedUpMessage(gate, lightningOnly(withdrawalTokens, owner, gate)));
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
      {/* A new tab, so the wallet stays open behind it; on a phone X may
          open in its app, or the text be copied there, and the line says
          where to come back to. */}
      <div className="flex flex-col items-center gap-2">
        <div className="flex flex-wrap items-center justify-center gap-2">
          <PressDepth
            onClick={() => {
              onLeaving?.();
              window.open(postIntent(gate, code, wallet.withdrawals.l1), "_blank", "noopener");
            }}
          >
            Post on X
          </PressDepth>
          <TextAction
            icon={copyStatus === "copied" ? CHECK_ICON : COPY_ICON}
            label="Copy the post's text"
            onClick={() => {
              onLeaving?.();
              copy(postText(gate, code, wallet.withdrawals.l1));
            }}
          >
            {copyStatus === "copied" ? "Copied" : copyStatus === "error" ? "Failed" : "Copy text"}
          </TextAction>
        </div>
        <p className="text-center text-[12px] leading-snug">After posting, come back to this page and paste your post's link below.</p>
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
  return message && <p role="alert" className="text-center shrink-0 px-2 pb-2 text-[12px] text-red-600 dark:text-red-400">{sentence(message)}</p>;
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

// The amount typed on the number pad, in ₿ or, at `price`, in dollars.
// A key that would take it over `limit` (Send's balance) or a pad that is
// `fixed` (a request that names its amount) shakes the figure instead.
// `refusal`: what the pad says of a key refused for the limit, the most it
// allows named, since the refused figure itself is not shown.
function useAmount({ price, initial = 0, limit = () => false, fixed = false, refusal = "Not enough balance" }) {
  const [amountStr, setAmountStr] = useState(initial ? String(initial) : "");
  const [inUsd, setInUsd] = useState(false);
  const [sats, setSats] = useState(initial || 0);
  const [scope, animate] = useAnimate();
  // The figure sits on the pane's clipped left edge, so it shakes to the
  // right of where it rests and back, never past that edge.
  const shake = () => scope.current && animate(scope.current, { x: [0, 10, 0, 7, 0, 3, 0] }, { duration: 0.4 });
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
  const satsFrom = (value, usd) => {
    if (!usd) return Number(value);
    const cents = Math.round(Number(value) * 100);
    return price ? Math.round(cents * 1e6 / price) : 0;
  };
  const enter = (text) => {
    if (fixed) return;
    const normalized = inUsd ? text.replace(",", ".") : text;
    const [whole, fraction] = normalized.split(".");
    if (!/^\d*(?:\.\d*)?$/.test(normalized) || whole.length > (inUsd ? MAX_USD_WHOLE_DIGITS : MAX_SATS_DIGITS)
        || (fraction !== undefined && (!inUsd || fraction.length > 2))) return;
    const value = normalized.startsWith(".") ? "0" + normalized : normalized;
    const next = satsFrom(value, inUsd);
    if (limit(next)) { overLimit(); return; }
    setAmountStr(value);
    setSats(next);
    return next;
  };
  const setCurrency = (usd) => {
    if (!price || usd === inUsd) return;
    setInUsd(usd);
    setAmountStr(usd ? dollarEntryFromSats(sats, price) : sats ? String(sats) : "");
  };
  // Put an amount on the pad, optionally retaining its display currency.
  const set = (value, keepCurrency = false) => {
    const usd = keepCurrency && inUsd;
    setAmountStr(usd ? dollarEntryFromSats(value, price) : value ? String(value) : "");
    setInUsd(usd);
    setSats(value);
  };
  return { amountStr, inUsd, sats, scope, shake, hit, refusal, enter, setCurrency, set };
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

function AmountLine({ amount, price, sub, large = false, centered = false }) {
  const text = amount.inUsd ? formatDollarInput(amount.amountStr) : formatBtc(amount.sats);
  const size = large ? CARD_AMOUNT_SIZE : 34;
  const figure = useFit(size);
  const value = (
    <div ref={amount.scope} className={`w-full min-w-0 tabular-nums ${centered ? "text-center" : ""}`}>
      <div ref={figure} style={{ fontSize: size }} className={`inline-flex whitespace-nowrap font-semibold tracking-tight ${large ? "leading-none" : "leading-tight"}`}>
        <Swap id={amount.inUsd ? "usd" : "btc"}>
          <Typed text={text} />
        </Swap>
      </div>
      <div className={`flex items-center gap-1 text-[12px] text-black dark:text-white ${centered ? "justify-center" : ""}`}>{sub}</div>
    </div>
  );
  return (
    <div className="min-w-0 pb-2">
      {price ? (
        <PressDepth
          depth={0}
          onClick={() => amount.setCurrency(!amount.inUsd)}
          aria-label={`${text}, show in ${amount.inUsd ? "satoshis" : "dollars"}`}
          wrapperClassName="w-full"
          className="h-auto! w-full! justify-start! border-0! bg-transparent! p-0! text-left dark:bg-transparent!"
        >
          {value}
        </PressDepth>
      ) : value}
    </div>
  );
}

// The code's tile's padding in its card, the same on every side; the row of
// Share or Copy sits in the bottom one.
const CARD_PAD = 36;

// A blank in Request's sentence, "Ask [amount] from [contact]": its value,
// or, dimmed, what it means left blank. A tap opens what fills it in the
// card under the sentence; `open` marks the blank whose filling is on show.
// `clear`: a control at its end that empties it.
function AskBlank({ label, open, onOpen, clear, children }) {
  return (
    <div className={`relative flex h-9 min-w-24 max-w-44 items-center gap-1 rounded-lg border border-current px-2 ${open ? "shadow-[inset_0_0_0_1px_currentColor]" : ""}`}>
      <button type="button" aria-label={label} aria-expanded={open} onClick={onOpen} className="absolute inset-0 rounded-lg" />
      <span className="pointer-events-none relative flex min-w-0 flex-1 items-baseline justify-center gap-1 whitespace-nowrap">{children}</span>
      {clear && <span className="relative shrink-0">{clear}</span>}
    </div>
  );
}

// Request: one sentence over the card, "Ask [amount] from [contact]", both
// blank at first: any amount, from anyone. The card under it shows the code
// of the request for the amount entered with Copy link under it, and, once a
// contact is chosen, Ask <name> beside Copy link, for that same amount; the
// number pad while the amount is being entered; the address book while a
// contact is being chosen. The frame's × steps back: from the pad or the
// address book to the card, and from the card it closes Request.
export function RequestPanel({ request, shown, checked = null, book, price, balance = null, header, contact = null, onCreate, onRetire = async () => {}, onReveal = async () => {}, onShow, actions, onAsk, viewRef, closeRef }) {
  const present = useIsPresent();
  const active = useRef(false);
  useLayoutEffect(() => {
    active.current = present;
    return () => { active.current = false; };
  }, [present]);
  const setShown = (entry) => {
    if (active.current) onShow(entry?.request ?? null);
  };
  // What the card shows under the sentence: "show" (the code, with Ask for
  // a chosen contact), "pad" or "book" (the address book). One asked from
  // another tab (`contact`) opens on the pad, its amount still to enter.
  const [view, setViewState] = useState(contact ? "pad" : "show");
  // The contact the sentence names, asked by Ask <name>; the code asks
  // anyone either way.
  const [picked, setPicked] = useState(contact);
  const page = useRef({ view, picked });
  page.current.picked = picked;
  const setView = (next) => {
    page.current.view = next;
    setViewState(next);
  };
  const current = shown ? shown.request : request;
  // `mode` "qr": the code is the request on show whenever the card shows it.
  if (viewRef) viewRef.current = { view, mode: "qr" };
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
  const ask = (amount) => {
    const replaces = made.current === undefined ? shown?.request : made.current;
    const run = asking.current.then(async () => {
      let entry = null;
      if (amount) entry = await onCreate(amount, "", made.current === undefined ? replaces : made.current);
      else await onReveal();
      made.current = entry?.request ?? null;
      setShown(entry);
      return entry;
    });
    asking.current = run.catch(() => {});
    return run;
  };
  const amount = useAmount({ price, initial: contact ? 0 : shown?.amount ?? 0 });
  // Verification can finish after the user starts typing.
  const edited = useRef(!!contact);
  useLayoutEffect(() => {
    if (!edited.current && amount.sats !== (shown?.amount ?? 0)) amount.set(shown?.amount ?? 0, true);
  }, [shown?.request, shown?.amount]);
  const enterAmount = (text) => {
    edited.current = true;
    amount.enter(text);
  };
  // What the code asks while the wallet makes the request for it: shown
  // at once, in the sentence, with the placeholder in place of the code.
  const [taking, setTaking] = useState(null);
  const takeVersion = useRef(0);
  const [error, setError] = useState("");
  // Sent to a contact: the button says so for a moment before Activity.
  const [asked, setAsked] = useState(false);
  useEffect(() => {
    if (!asked || !present) return;
    const timer = setTimeout(() => onAsk(null), 450);
    return () => clearTimeout(timer);
  }, [asked, present]);
  // None once the tab starts to leave: this panel fades out with the
  // request it last rendered. The footer is outside the inert pane, so
  // remove the code and disable copying as the panel leaves.
  const uri = !present || taking ? "" : current ? payUrl(current) : "";
  const askedAmount = taking?.amount ?? shown?.amount ?? 0;
  const askedMemo = taking ? "" : shown?.memo ?? "";
  const sameTerms = amount.sats === askedAmount;
  // The code is on show: the sentence says what it asks, whatever was
  // typed on the pad and left without Done.
  const onCode = view === "show";
  const displayedAmount = onCode && !sameTerms ? {
    ...amount,
    sats: askedAmount,
    amountStr: !askedAmount ? "" : amount.inUsd ? dollarEntryFromSats(askedAmount, price) : String(askedAmount),
  } : amount;
  const savedNote = view === "pad" && sameTerms ? askedMemo : "";
  const offered = useOffered(uri && onCode ? uri : "", checked);
  // The requests this panel's Copy link or Share handed out: one of them
  // stays in Activity when a contact is asked.
  const handed = useRef(new Set());
  const copyCurrent = () => {
    if (!uri) return;
    handed.current.add(current);
    handOut(current, offered, (check) => copy(uri, offered, check));
  };
  const handOutCode = () => {
    if (uri && canShare) {
      handed.current.add(current);
      handOut(current, offered, share);
    } else copyCurrent();
  };
  const openPad = () => {
    if (onCode && !sameTerms) amount.set(askedAmount, true);
    setError("");
    setView("pad");
  };
  // Back from the pad to the card: the code keeps what it asks, and so does
  // Ask <name>.
  const closePad = () => {
    amount.set(askedAmount, true);
    setView("show");
  };
  const openBook = () => {
    people.setPanel({ view: "list" });
    setError("");
    setView("book");
  };
  // Back from the address book: to the pad when it holds an amount the code
  // does not ask yet, otherwise to the card.
  const closeBook = () => setView(!sameTerms ? "pad" : "show");
  // The card again, its code the request for the amount entered: made now
  // where the code asks another amount.
  const openRequest = () => {
    setView("show");
    setError("");
    if (sameTerms) return;
    const version = ++takeVersion.current;
    setTaking({ amount: amount.sats });
    ask(amount.sats)
      .catch((e) => {
        if (takeVersion.current !== version) return;
        setError(uiError(e, "Could not save request"));
        if (page.current.view === "show") setView("pad");
      })
      .finally(() => {
        if (takeVersion.current === version) setTaking(null);
      });
  };
  // Choosing a contact keeps the amount entered and shows the card, its code
  // the request for that amount, as Done does; the pad opens only from the
  // amount's blank.
  const pickContact = (person) => {
    const next = { ...person, view: book.view };
    page.current.picked = next;
    setPicked(next);
    openRequest();
  };
  // The contact's blank emptied: the code stays, for the amount entered,
  // without Ask <name>.
  const clearContact = () => {
    page.current.picked = null;
    setPicked(null);
    if (view === "pad") setError("");
    else openRequest();
  };
  const [busy, setBusy] = useState(false);
  // Ask <name> sends the contact a request of its own, signed on a fresh
  // address, which Activity shows as "You asked <name>" until it is paid or
  // cancelled. The code's request made here for the same amount (by Done,
  // or by choosing the contact) is then retired, unless Copy link or Share
  // handed it out: Activity leaves it out while it stays open and unpaid,
  // so one ask does not read as two open requests, the plain one never
  // closed by the contact's payment. Its code may have been scanned, so a
  // payment to it still shows its row.
  const askContact = async () => {
    setBusy(true);
    setError("");
    try {
      await onAsk(picked, askedAmount, "");
      const own = made.current;
      if (own && own === current && !handed.current.has(own)) {
        made.current = undefined;
        await onRetire(own).catch(() => {});
      }
      setAsked(true);
    } catch (e) {
      setError(uiError(e, `Could not ask ${picked.name}`));
    }
    setBusy(false);
  };
  // Contact details use the same contact book as the Contacts tab.
  const people = usePeople(book.view);
  useLayoutEffect(() => {
    if (!closeRef || !present) return;
    const back = view === "book" && people.panel.view !== "list" ? () => people.setPanel({ view: "list" })
      : view === "book" ? closeBook
      : view === "pad" ? closePad
      : null;
    closeRef.current = back;
    return () => { if (closeRef.current === back) closeRef.current = null; };
  });
  // In the browser's history, as many steps back as presses of the frame's
  // × before it leaves Request (screen-history.js).
  useBackSteps(closeRef && present && (view === "book" ? 1 + (people.panel.view !== "list" ? 1 : 0) + (sameTerms ? 0 : 1) : view === "pad" ? 1 : 0));

  const blankAmount = !displayedAmount.amountStr || (view !== "pad" && !displayedAmount.sats);
  const equivalent = blankAmount ? "" : displayedAmount.inUsd ? formatBtc(displayedAmount.sats) : formatUsd(displayedAmount.sats, price);
  const sub = [equivalent, savedNote].filter(Boolean).join(" · ");
  const heading = (
    <div role="group" aria-label={view === "pad" ? "Edit requested amount" : `Requested amount, ${displayedAmount.sats ? formatBtc(displayedAmount.sats) : "any amount"}${onCode && askedMemo ? `, ${askedMemo}` : ""}${picked ? `, from ${picked.name}` : ""}`}
      data-wallet-keyboard-secondary={view === "book" ? "" : undefined}
      className="wallet-amount-top shrink-0 px-2 pb-2">
      {/* Two rows, "Ask [amount]" over "from [contact]", where one is too
          narrow. The rows' tops line up, so the line under the amount's
          blank (its other currency, a saved message) hangs below it alone,
          centred on it, and never moves "from [contact]". It keeps its room
          while empty (any amount, no price yet), so the card under it does
          not move when it fills. */}
      <div className="flex flex-wrap items-start justify-center gap-x-2 gap-y-1.5 text-[15px]">
        <div ref={amount.scope} className="flex items-start gap-2">
          <span className="flex h-9 items-center">Ask</span>
          <div className="flex min-w-0 flex-col items-center">
            <AskBlank label={displayedAmount.sats ? "Edit amount" : "Add amount"} open={view === "pad"} onOpen={view === "pad" ? undefined : openPad}>
              {!blankAmount && <span>{displayedAmount.inUsd ? "$" : "₿"}</span>}
              {/* Typed on the wallet's own number pad, never the system keyboard. */}
              <output aria-label="Amount" className={`min-w-0 truncate tabular-nums ${blankAmount ? "opacity-50" : ""}`}>{blankAmount ? "any amount" : displayedAmount.amountStr}</output>
            </AskBlank>
            <div className="wallet-amount-sub mt-1 max-w-44 truncate text-center text-xs">{sub || " "}</div>
          </div>
        </div>
        <div className="flex min-w-0 items-center gap-2">
          <span>from</span>
          <AskBlank label={picked ? "Choose another contact" : "Choose a contact to ask"} open={view === "book"} onOpen={view === "book" ? undefined : openBook}
            clear={picked && (
              // A flat ×, inside the blank. Not `FlatClose`: Escape steps
              // back (the frame's ×), it does not clear the contact.
              <PressDepth depth={0} aria-label="Clear contact" onClick={clearContact} className="h-7! w-7! border-0! px-0!">
                <Icon path={CLOSE_ICON} className="size-[12px]" />
              </PressDepth>
            )}>
            <output aria-label="From" className={`min-w-0 truncate ${picked ? "" : "opacity-50"}`}>{picked ? picked.name : "anyone"}</output>
          </AskBlank>
        </div>
      </div>
    </div>
  );
  // The address book lists only who can be asked: no contact requests, and
  // no Add contact.
  const addressBook = (
    <InlineContactPicker>
      {filter => (
        <ContactRows inline bottomDivider contacts={book.contacts.filter(c => c.name.toLowerCase().includes(filter))}
          allContacts={book.contacts} sent={book.sent} empty={!filter && !book.contacts.length}
          panel={people.panel} onPanel={people.setPanel} nameField={people.nameField} actions={actions} onRequestPick={pickContact} />
      )}
    </InlineContactPicker>
  );
  // Under the code, beside Copy link: the same request, sent to the contact.
  const askButton = picked && (
    <PressDepth tilt={0} onClick={askContact} disabled={busy || asked} wrapperClassName="min-w-0 shrink" className="request-ask h-8! max-w-full min-w-0 px-3! text-[13px]!">
      <Swap id={asked ? "asked" : "ask"} className="min-w-0 max-w-full gap-1.5">
        <Icon path={asked ? CHECK_ICON : PERSON_ICON} className="size-[16px] shrink-0" />
        <span className="min-w-0 truncate">{asked ? "Asked" : `Ask ${picked.name}`}</span>
      </Swap>
    </PressDepth>
  );
  return (
    <>
      {header &&
        createPortal(
          <AnimatePresence initial={false}>
            <Fade instantExit key="balance" className="wallet-titled-balance absolute inset-x-0 top-0">
              <Balance balance={balance} usd={formatUsd(balance, price)} />
            </Fade>
          </AnimatePresence>,
          header,
        )}
      <div className="relative flex min-h-0 flex-1 flex-col overflow-x-hidden">
        <CardError message={error} />
        <BoxFrame flat view="code">
          <QrCard
            uri={uri}
            canShare={canShare}
            copied={status === "copied"}
            onCopy={copyCurrent}
            onHandOut={handOutCode}
            cover={view === "book" ? addressBook : null}
            ask={view === "show" ? askButton : null}
            editor={view === "pad" && (
              <TextAction icon={CHECK_ICON} onClick={openRequest}>Done</TextAction>
            )}
            pad={view === "pad" && <NumberPad amount={amount} onChange={enterAmount} />}
            memo={onCode ? askedMemo : ""}
            heading={heading}
            message={<CardNotice />}
          />
        </BoxFrame>
      </div>
    </>
  );
}

// A contact page or form is bound to the wallet whose contacts it shows.
function usePeople(view) {
  const nameField = useRef(null);
  // What the contacts card shows (`ContactRows`); the form's name field is
  // focused in the tap that opens it, unless the form opens on Scan, where
  // `AddContact` focuses it on turning to Paste.
  const [shown, setPanelState] = useState({ panel: { view: "list" }, wallet: view });
  const panel = sameShown(shown.wallet, view) ? shown.panel : { view: "list" };
  const setPanel = (next) => {
    flushSync(() => setPanelState({ panel: next, wallet: view }));
    if (NAMED_VIEWS.includes(next.view) && !(next.view === "add" && next.scan)) nameField.current?.focus({ preventScroll: true });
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

function WalletSettings({ actions, acceptCards, onCourierChanged }) {
  const view = useWalletView();
  const [page, setPage] = useState({ name: "settings", view });
  const open = (name) => setPage({ name, view });
  const name = sameShown(page.view, view) ? page.name : "settings";
  // A page under Settings is a step back in the browser's history (screen-history.js).
  useBackSteps(useIsPresent() && name !== "settings");
  const [courier, setCourier] = useState(() => wallet.courier());
  const reportsOn = useReportsOn();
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
  if (name === "backup") return (
    <>
      <div className="flex shrink-0 justify-end"><FlatClose label="Close the backup words" onClick={() => open("settings")} /></div>
      <ActivityLayout history={<BackupWords />} />
    </>
  );
  if (name === "report") return (
    <>
      <div className="flex shrink-0 justify-end"><FlatClose label="Close report an issue" onClick={() => open("settings")} /></div>
      <div className="no-scrollbar min-h-0 flex-1 overflow-y-auto px-0.5 pb-4">
        <ReportPage screen="settings" onDone={() => open("settings")} />
      </div>
    </>
  );
  if (name === "courier") {
    const take = async (url) => {
      await wallet.setCourier(view, url);
      setCourier(wallet.courier());
      await onCourierChanged();
    };
    return <CourierList courier={courier} onPick={take} onAdd={async url => { await wallet.checkCourier(url); await take(url); }} onBack={() => open("settings")} />;
  }
  return <SettingsList courier={courier} onCourier={() => open("courier")} acceptCards={acceptCards} onBackup={() => open("backup")} shareCard={shareCard} onShareCard={toggleShareCard} onReport={reportsOn ? () => open("report") : null} />;
}

// A short message as the first row of a list card, above its rows: it opens
// to its height, so the rows move down with it, and closes the same way. A
// row like the others, in red for an error, with its × where it can be
// dismissed. `message`: `{ key, text, error, onDismiss, onOpen, action }`, or none;
// `quiet` (`{ icon, label, onClick }`) in place of `text`: the row is that
// one quiet action. `dismissLabel` names its × (Dismiss). `instant`: the row
// is shown and taken away at once, not opened and closed: one whose message
// another view shows as it takes over (a contact's removal error, said on its
// page) leaves no copy behind while it would close.
function CardMessage({ message }) {
  const row = message && (
    <div className="flex items-center gap-2 border-b border-black py-3 pl-3.5 pr-3 dark:border-white">
      {message.onOpen ? (
        <PressDepth depth={0} onClick={message.onOpen} aria-label={`${message.text}. Open Activity`} wrapperClassName="min-w-0 flex-1" className="h-auto! w-full justify-between! gap-2! border-0! px-0! text-left text-[14px]! font-medium!">
          <span role="status" className="min-w-0 flex-1 truncate">{message.text}</span>
          <span className="shrink-0 text-[12px] font-normal">Activity ›</span>
        </PressDepth>
      ) : message.quiet ? (
        <div className="min-w-0 flex-1">
          <TextAction icon={message.quiet.icon} onClick={message.quiet.onClick}>{message.quiet.label}</TextAction>
        </div>
      ) : (
        <p role={message.error ? "alert" : "status"} className={`min-w-0 flex-1 text-[14px] font-medium leading-snug ${message.error ? "text-center text-red-600 dark:text-red-400" : ""}`}>{message.text}</p>
      )}
      {message.action && (
        <PressDepth depth={2} onClick={message.action.onClick} className="h-8! shrink-0 text-[12px]!">{message.action.label}</PressDepth>
      )}
      {message.onDismiss && (
        <PressDepth depth={0} aria-label={message.dismissLabel ?? "Dismiss"} onClick={message.onDismiss} className="h-8! w-8! shrink-0 border-0! px-0!">
          <Icon path={CLOSE_ICON} className="size-[12px]" />
        </PressDepth>
      )}
    </div>
  );
  if (message?.instant) return <div className="shrink-0">{row}</div>;
  return (
    <div className="shrink-0">
      <AnimatePresence initial={false}>
        {message && <Collapse key={message.key}>{row}</Collapse>}
      </AnimatePresence>
    </div>
  );
}

// A form field's small caption, above it.
const FIELD_CAPTION = "text-[12px] leading-[16px] text-black/60 dark:text-white/60";

// The contacts card's views with a name field: adding a contact, an
// introduction, a contact's page (rename, courier, requests sent).
const NAMED_VIEWS = ["add", "intro", "contact"];

// Shared contacts card. The balance header opens the public card. Add
// contact lives below the rows on the Contacts tab only (never on Send's
// `onPick` or Request's `onRequestPick` lists), and Contact list returns
// from either form.
// The host keeps the current view in panel. A tap on a contact opens
// its actions in place, one row at a time: Send, Request, Edit (its page, the
// "contact" view) and Remove, which a second tap confirms, the same on every
// tab; one still pending has them too. While Remove waits for that tap, a
// contact with open requests sent to it says what becomes of them, as its
// page's Remove contact does. While a removal
// runs (`removal`, the host's, wherever it was asked), every row's Remove is
// greyed, and so is the Edit of the contact being removed. A removal that
// fails says why (`removalError`, the host's, until `onDismissRemovalError`
// or the next removal) once, wherever it is when it answers or later: on the
// page of the contact it was asked of, while that is shown, otherwise in the
// card's first row.
// Request is greyed for a contact whose card names no courier: it takes no
// requests. `introductions` with no request come first, each opening its own
// view in the card to accept or dismiss; one that carries a request is
// Activity's. Send passes `onPick` and any remembered X handles to pick a
// recipient for review. A contact whose card names no courier is dimmed,
// since they can only be paid by handing over the proof file. `message` is
// the card's first row; a view's own takes its place while it shows.
// `allContacts`: every contact, which the form checks a new name against.
// `cover` (Send's typed request) takes the place of the card's content.
// `top`: what the list starts with, above the contact requests (the
// Contacts tab's card of your own).
// `heading`: the label over the contacts' rows (the Contacts tab's "Your
// contacts"), shown while there are any; each row then starts with its
// round face, a person or the X mark.
// `handles`: X handles listed with the contacts (`[{ handle, shown, name
// }]`), each tipped with `onTip`. With `onRemoveHandle` (the Contacts tab's
// saved X contacts) a tap opens a handle's actions, Tip and Remove, which
// a second tap confirms. `onAddHandle`: Add contact also takes an X handle,
// saved with it unless it is one of `savedHandles` (lowercase) already.
function ContactRows({ contacts, allContacts, inline = false, bottomDivider = false, showListAdd = true, introductions: all = [], sent = [], empty, message, panel = { view: "list" }, onPanel, onAdded, nameField, actions, removal = null, removalError = null, onDismissRemovalError, onSend, onRequest, onPick, onRequestPick, handles = [], onTip, onRemoveHandle, savedHandles = [], onAddHandle, pickingDisabled = false, cover, top = null, heading = null }) {
  // An introduction that carries a request is Activity's, among the history.
  // Request's address book (`onRequestPick`) lists only who can be asked: a
  // contact request, which is nobody's contact yet, is not among them.
  const introductions = onRequestPick ? [] : all.filter((intro) => !intro.requests.length);
  const [own, setOwn] = useState(null);
  // The contact request being dismissed, by its mailbox: its answers wait.
  const [dismissing, setDismissing] = useState(null);
  const box = useBox();
  const [openId, setOpenId] = useState(null);
  useEffect(() => {
    setOwn(null);
    setOpenId(null);
    setRemovingContact(null);
  }, [panel.view]);
  const view = panel.view;
  // Contact list closes `cover`, as it does a form.
  const away = !!cover || NAMED_VIEWS.includes(view);
  const noMatches = !contacts.length && !introductions.length && !handles.length;
  // Inline pickers keep Add contact below the scrolling rows.
  // Add contact has no Contact list: the × at the top closes it.
  const showFooter = away && view !== "add";
  const addContact = (
    <button type="button" aria-label="Add contact" onClick={() => onPanel({ view: "add" })}
      className={`flex shrink-0 select-none items-center justify-center border-black outline-none focus-visible:bg-black/5 active:bg-black/5 dark:border-white dark:focus-visible:bg-white/10 dark:active:bg-white/10 ${inline ? `py-1.5 ${noMatches ? "w-12 self-stretch border-l" : "w-full"}` : `w-full border-b py-3 ${!noMatches && !bottomDivider ? "border-t" : ""}`}`}
      style={{ touchAction: "manipulation", WebkitTapHighlightColor: "transparent" }}>
      <Icon path={ADD_ICON} className="size-[20px]" />
    </button>
  );
  const toggle = (id) => () => {
    setOpenId((now) => (now === id ? null : id));
    setRemovingHandle(null);
    setRemovingContact(null);
  };
  // Whether `form`, the panel a save began on, is still the one shown: a
  // save that answers after it was left (closed, or another form opened)
  // does not move whatever shows now.
  const panelNow = useRef(panel);
  panelNow.current = panel;
  useEffect(() => () => { panelNow.current = null; }, []);
  const showing = (form) => panelNow.current === form;
  // The saved X handle whose Remove was tapped once: the next tap removes it.
  const [removingHandle, setRemovingHandle] = useState(null);
  const removeHandle = async (handle, shown) => {
    if (removingHandle !== handle) return setRemovingHandle(handle);
    setRemovingHandle(null);
    try {
      await onRemoveHandle(handle);
      setOpenId(null);
    } catch (e) {
      const text = uiError(e, `Could not remove @${shown}`);
      setOwn({ key: text, text, error: true, onDismiss: () => setOwn(null) });
    }
  };
  // The contact whose row's Remove was tapped once, by its id: the next tap
  // removes it (`removeContact`, as its page's Remove contact does).
  // `removal`: the contact being removed, while `removeContact` runs, kept
  // by the host so it outlives these rows (the tab left and opened again),
  // and counting a removal asked on a contact's page; every row's Remove is
  // greyed until it answers, so a removal is asked once, and so is the Edit
  // of the contact being removed, whose page would show it gone. A tap is
  // judged by the state when it lands, read from refs: a closing row's
  // Remove (still shown while it collapses, with the handler of its last
  // render) does nothing once another row is open or its own is closed, and
  // a tap removes only the open row's contact, armed for it. `busyNow`
  // refuses a tap landing before the host's removal is shown here.
  const [removingContact, setRemovingContact] = useState(null);
  const armedNow = useRef(null);
  armedNow.current = removingContact;
  const openNow = useRef(null);
  openNow.current = openId;
  const removalNow = useRef(null);
  removalNow.current = removal;
  const busyNow = useRef(false);
  const removeContactRow = async (c) => {
    if (busyNow.current || removalNow.current !== null || openNow.current !== c.id) return;
    if (armedNow.current !== c.id) {
      armedNow.current = c.id;
      return setRemovingContact(c.id);
    }
    armedNow.current = null;
    setRemovingContact(null);
    busyNow.current = true;
    try {
      await actions.removeContact(c.id);
      // Another row opened meanwhile stays open.
      setOpenId((now) => (now === c.id ? null : now));
    } catch {
      // The host keeps why (`removalError`), shown by the Contacts card
      // mounted when it answers, this one or one opened since: on its list,
      // or on the contact's page if that is shown.
    } finally {
      busyNow.current = false;
    }
  };
  // Requests sent to a contact stay listed once settled; only open ones are counted.
  const openRequests = (c) => sent.filter((r) => r.contact === c.id && r.state === "open");
  const openTo = (c) => openRequests(c).length;
  // The request being cancelled from a contact's row, by its hash.
  const [cancelling, setCancelling] = useState(null);
  // A contact's open requests, in its row's expansion: what each asks for,
  // with Cancel once the contact has accepted (a request sent before that
  // travelled in an introduction, which cannot be withdrawn). While its
  // Remove waits for a second tap, a line under them says what removal does
  // to them, as its page's Remove contact does: cancels them, or, where the
  // contact cannot be sent a message (pending, or its card names no
  // courier), only forgets them.
  const openRequestNotes = (c) => openTo(c) > 0 && (
    <div className="flex flex-col gap-1">
      <span className="text-[12px] font-semibold">{openTo(c) === 1 ? "Open request" : "Open requests"}</span>
      {c.pending && <p className="text-[12px] leading-snug">They can be cancelled once they have accepted.</p>}
      {[...openRequests(c)].reverse().map((r) => {
        const amount = r.amount ? formatBtc(r.amount) : "Any amount";
        return (
          <div key={r.hash} className="flex items-center justify-between gap-2 text-[12px]">
            <span className="min-w-0 truncate">{amount}{r.memo ? ` · ${r.memo}` : ""}</span>
            {!c.pending && (
              <PressDepth disabled={cancelling !== null} aria-label={`Cancel the request for ${amount}`} className="h-8! shrink-0 px-2! text-[12px]!"
                onClick={async () => {
                  setCancelling(r.hash);
                  try {
                    await actions.cancelRequest(c.id, r.hash);
                  } catch (e) {
                    const text = uiError(e, "Could not cancel the request");
                    setOwn({ key: text, text, error: true, onDismiss: () => setOwn(null) });
                  } finally {
                    setCancelling(null);
                  }
                }}>
                Cancel
              </PressDepth>
            )}
          </div>
        );
      })}
      {removingContact === c.id && (
        <p role="status" className="text-[12px] leading-snug">
          {!c.pending && c.card_courier
            ? `Removing ${c.name} cancels ${openTo(c) === 1 ? "it" : "them"}.`
            : `Removing ${c.name} cannot cancel ${openTo(c) === 1 ? "it" : "them"}${c.pending ? " before they accept" : ""}: ${openTo(c) === 1 ? "it is" : "they are"} forgotten, and could still be paid.`}
        </p>
      )}
    </div>
  );
  const xMark = (
    <span aria-hidden="true" className="wallet-x-recipient-mark grid size-5 shrink-0 place-items-center rounded-full border border-current">
      <XLogo className="size-2.5" />
    </span>
  );
  const picked = ({ key, title, description, label = title, onClick, dim, isHandle }) => (
    <li key={key} className="border-b border-black last:border-b-0 dark:border-white">
      <button
        type="button"
        onClick={onClick}
        disabled={!onClick || pickingDisabled}
        aria-label={label}
        aria-description={description}
        className={`wallet-contact-row flex w-full select-none px-3.5 py-3 text-left outline-none focus-visible:bg-black/5 active:bg-black/5 disabled:opacity-50 dark:focus-visible:bg-white/10 dark:active:bg-white/10 ${onPick ? "min-h-11 items-center gap-2" : "flex-col items-start"}`}
        style={{ touchAction: "manipulation", WebkitTapHighlightColor: "transparent" }}
      >
        <span className={`w-full truncate text-[14px] font-medium ${dim ? "opacity-50" : ""}`}>{title}</span>
        {isHandle && xMark}
        {onPick ? <Icon path={CHEVRON_RIGHT_ICON} className="size-4 shrink-0" /> : <span className="w-full truncate text-[12px]">{description}</span>}
      </button>
    </li>
  );
  const tipRecipients = handles.map(({ handle, shown, name = "" }) => ({
    key: `x:${handle}`, handle, shown, name, title: `@${shown}`, label: `Tip @${shown} on X`, isHandle: true,
    onClick: () => onTip(handle),
  }));
  const recipients = onPick && [
    ...contacts.map((c) => ({
      key: `contact:${c.id}`, title: c.name, label: `Pay ${c.name}`, dim: !c.card_courier,
      description: !c.card_courier ? "Pays directly only: no requests" : openTo(c) ? `${openTo(c)} open request${openTo(c) === 1 ? "" : "s"}` : c.pending ? "Added" : hostOf(c.card_courier),
      onClick: () => onPick(c),
    })),
    ...tipRecipients,
  ].sort((a, b) => a.title.replace(/^@/, "").localeCompare(b.title.replace(/^@/, ""), undefined, { sensitivity: "base" }));
  return (
    <div className={`flex min-h-0 flex-1 flex-col overflow-hidden ${inline ? "" : box}`}>
      <CardMessage message={own ?? (removalError && !(view === "contact" && panel.contact.id === removalError.id) && { key: `removal:${removalError.id}:${removalError.text}`, text: removalError.text, error: true, instant: true, onDismiss: onDismissRemovalError }) ?? message} />
      <CardNotice />
      <div className="relative min-h-0 flex-1">
        <AnimatePresence initial={false}>
          <Fade key={cover ? "cover" : view} instantExit className="absolute inset-0 flex flex-col">
            {cover ? (
              <div className="no-scrollbar min-h-0 flex-1 overflow-y-auto p-3">{cover}</div>
            ) : view === "intro" ? (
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
            ) : view === "contact" ? (
              <div className="no-scrollbar min-h-0 flex-1 overflow-y-auto p-3">
                <ContactDetail
                  contact={allContacts.find((c) => c.id === panel.contact.id) ?? panel.contact}
                  contacts={allContacts}
                  sent={sent.filter((r) => r.contact === panel.contact.id)}
                  courier={wallet.courier()}
                  nameField={nameField}
                  actions={actions}
                  removalError={removalError?.id === panel.contact.id ? removalError : null}
                  onDismissRemovalError={onDismissRemovalError}
                  onBack={() => onPanel({ view: "list" })}
                />
              </div>
            ) : view === "add" ? (
              <div className="flex min-h-0 flex-1 flex-col p-3">
                <AddContact
                  contacts={allContacts}
                  initialCard={panel.card}
                  startScanning={!!panel.scan}
                  nameField={nameField}
                  onMessage={setOwn}
                  onAdd={async (name, card) => {
                    const form = panel;
                    await actions.addContact(name, card);
                    // Saved after the form was left (another form open
                    // since, say): it goes nowhere.
                    if (!showing(form)) return;
                    if (onAdded) onAdded(form);
                    else onPanel({ view: "list" });
                  }}
                  savedHandles={savedHandles}
                  onAddHandle={onAddHandle && (async (contact) => {
                    const form = panel;
                    await onAddHandle(contact);
                    if (showing(form)) onPanel({ view: "list" });
                  })}
                />
              </div>
            ) : (
              <>
              <div data-wallet-keyboard-list={onRequestPick ? "" : undefined}
                className={`no-scrollbar min-h-0 flex-1 overflow-y-auto ${onRequestPick ? "overscroll-y-contain" : ""}`}>
      {top}
      {introductions.map((intro) => (
        // Not a contact yet: a dashed card set in from the list's edges, with
        // an icon and its two answers in it, so it cannot be read as one of
        // the contact rows under it. Accept opens the form that names the
        // contact; Dismiss deletes the request at once, naming no payment
        // request it carried (none here: one that arrived since makes it
        // Activity's, and the wallet refuses, deleting nothing).
        <div key={intro.mailbox} role="group" aria-label={`Contact request from ${shortAddress(intro.mailbox)}`}
          className="wallet-contact-request mx-2 my-2 flex flex-wrap items-center gap-x-2 gap-y-1.5 rounded-[10px] border-2 border-dashed border-black px-2.5 py-2 dark:border-white">
          <Icon path={PERSON_ICON} className="size-5 shrink-0" />
          <div className="min-w-0 flex-1 basis-40">
            <p className="truncate text-[14px] font-medium">Contact request from: <span className="tabular-nums">{shortAddress(intro.mailbox)}</span></p>
            {timeAgoAt(intro.timestamp) && <p className="truncate text-[12px] tabular-nums">{timeAgoAt(intro.timestamp)}</p>}
          </div>
          <div className="ml-auto flex shrink-0 items-center gap-1.5">
            <PressDepth depth={0} disabled={dismissing === intro.mailbox}
              onClick={async () => {
                setDismissing(intro.mailbox);
                try {
                  await actions.dismissIntroduction(intro.mailbox, intro.requests.map((r) => r.hash));
                } catch (e) {
                  const text = uiError(e, "Could not dismiss the contact request");
                  setOwn({ key: text, text, error: true, onDismiss: () => setOwn(null) });
                } finally {
                  setDismissing(null);
                }
              }}
              className="h-8! px-2.5! text-[12px]!">Dismiss</PressDepth>
            <PressDepth depth={0} disabled={dismissing === intro.mailbox}
              onClick={() => onPanel({ view: "intro", introduction: intro })}
              className="h-8! bg-black! px-2.5! text-[12px]! font-semibold! text-white! dark:bg-white! dark:text-black!">Accept</PressDepth>
          </div>
        </div>
      ))}
      {heading && !onPick && !onRequestPick && (contacts.length > 0 || tipRecipients.length > 0) && (
        <h2 className={CONTACTS_LABEL}>{heading}</h2>
      )}
      <ul aria-label={onPick ? "Recipients" : undefined} className={`relative ${bottomDivider ? "border-current not-empty:border-b" : ""}`}>
        {/* A picker's rows have no exit: outside AnimatePresence, which
            would keep one filtered out for a frame, beside the empty line. */}
        {recipients ? recipients.map(picked) : onRequestPick ? contacts.map((c) => picked({
          key: c.id, title: c.name,
          description: c.card_courier ? hostOf(c.card_courier) : "No courier: requests cannot reach them",
          onClick: c.card_courier && (() => onRequestPick(c)),
        })) : (
        <AnimatePresence initial={false}>
          {contacts.map((c) => (
            <HistoryRow
              key={c.id}
              avatar={heading && <RowFace path={PERSON_ICON} />}
              title={c.name}
              meta={!c.card_courier ? "No courier: send the coin proof yourself" : openTo(c) ? `${openTo(c)} open request${openTo(c) === 1 ? "" : "s"}` : c.pending ? "Added" : hostOf(c.card_courier)}
              label={c.name}
              open={openId === c.id}
              onToggle={toggle(c.id)}
              notes={openRequestNotes(c)}
              // Flat and inline, as Activity's row actions are: no rule above.
              inlineActions
              actionsLabel="Contact actions"
              actions={
                <>
                  <ActivityAction icon={SEND_ICON} label="Send" name={`Send to ${c.name}`} onClick={() => onSend(c)} />
                  <ActivityAction icon={QR_ICON} label="Request" name={`Request from ${c.name}`} onClick={() => onRequest(c)} disabled={!c.card_courier} />
                  <ActivityAction icon={EDIT_ICON} label="Edit" name={`Edit ${c.name}`} onClick={() => onPanel({ view: "contact", contact: c })} disabled={removal === c.id} />
                  <ActivityAction icon={DELETE_ICON} label={removingContact === c.id ? `Remove ${c.name}?` : "Remove"} name={removingContact === c.id ? `Remove ${c.name}?` : `Remove ${c.name}`} onClick={() => removeContactRow(c)} disabled={removal !== null} />
                </>
              }
            />
          ))}
          {tipRecipients.map(({ key, handle, shown, name, title, label, onClick }) => (
            heading && onRemoveHandle ? (
              // A saved X contact: the X mark first says what it is, its X
              // display name under the handle once known. A tap opens its
              // actions, flat and inline as a contact's are.
              <HistoryRow key={key} avatar={<RowFace x className="wallet-x-recipient-mark" />} title={title} meta={name || null} label={title}
                open={openId === key} onToggle={toggle(key)}
                inlineActions
                actionsLabel="Contact actions"
                actions={
                  <>
                    <ActivityAction icon={SEND_ICON} label="Tip" name={label} onClick={onClick} />
                    <ActivityAction icon={DELETE_ICON} label={removingHandle === handle ? `Remove @${shown}?` : "Remove"} name={removingHandle === handle ? `Remove @${shown}?` : `Remove @${shown}`} onClick={() => removeHandle(handle, shown)} />
                  </>
                }
              />
            ) : heading ? (
              // The X mark first says what Tip on X did: no line under the handle.
              <HistoryRow key={key} avatar={<RowFace x className="wallet-x-recipient-mark" />} title={title} meta={null} label={label} onPress={onClick} />
            ) : (
              <HistoryRow key={key} title={title} meta="Tip on X" right={xMark} label={label} onPress={onClick} />
            )
          ))}
        </AnimatePresence>
        )}
      </ul>
      {!inline && noMatches && (empty ? (
        <EmptyState icon={PERSON_ICON}>{onPick ? "No contacts yet" : "No contacts yet. Add one with their contact card, or share yours so they can add you."}</EmptyState>
      ) : (
        <EmptyState icon={PERSON_ICON}>{onTip ? "No matching recipients" : "No contact by that name"}</EmptyState>
      ))}
      {!inline && showListAdd && !onRequestPick && !onPick && addContact}
              </div>
              {/* Request's address book only chooses among the contacts
                  there are: it offers no Add contact. */}
              {inline && (!onRequestPick || noMatches) && (
                <div className="flex shrink-0 items-center border-t border-black dark:border-white">
                  {noMatches && <p className="flex-1 px-3 py-1.5 text-[12px]">{empty ? "No contacts yet" : "No contact by that name"}</p>}
                  {!onRequestPick && addContact}
                </div>
              )}
              </>
            )}
          </Fade>
        </AnimatePresence>
      </div>
      {showFooter && <div
        className="flex shrink-0 items-center justify-between border-t border-black px-1.5 py-1 dark:border-white">
        <div className="ml-auto">
          <TextAction icon={LIST_ICON} onClick={() => onPanel({ view: "list" })}>Contact list</TextAction>
        </div>
      </div>}
    </div>
  );
}

// The top of Contacts, a card in an outlined box: this wallet's own contact
// card, whose Share opens it over the whole screen, and, on networks with X
// tips (`handles`, `{ links, full, onOpen }`), a row of chips under it: the
// X handles whose tips arrive here, each opening its claim, then, until
// MAX_LINKED_HANDLES are linked, the chip that links one more, which starts
// Sign in with X (`onOpen(null)`).
function YouSection({ onShare, handles = null }) {
  const linked = handles?.links ?? [];
  const chip = "inline-flex h-7 max-w-full items-center gap-1.5 rounded-full border border-black/40 bg-white px-2.5 text-[12px] font-medium outline-none focus-visible:ring-2 focus-visible:ring-black active:bg-black/5 pointer-coarse:h-9 dark:border-white/40 dark:bg-black dark:focus-visible:ring-white dark:active:bg-white/10";
  const linkLabel = linked.length ? "Link another X handle" : "Link your X account";
  return (
    <section aria-label="You" className="mx-3.5 mt-3 flex shrink-0 flex-col gap-2.5 rounded-2xl border border-black p-3 dark:border-white">
      <PressDepth depth={0} aria-label="Share my contact" aria-haspopup="dialog" onClick={onShare} wrapperClassName="w-full rounded-xl!" className="h-auto! w-full justify-start! gap-3! rounded-xl! border-0! bg-transparent! p-0! text-left font-normal!">
        <RowFace path={PERSON_ICON} />
        <span className="flex min-w-0 flex-1 flex-col">
          <span className="truncate text-[14px] font-medium">Your contact card</span>
          <span className="truncate text-[12px]">{linked.length ? "Tips to your X handles come here" : "Others add you as a contact with it"}</span>
        </span>
        <Icon path={SHARE_ICON} className="size-[20px] shrink-0" />
      </PressDepth>
      {handles && (
        <div className="flex flex-wrap gap-1.5">
          {linked.map((entry) => (
            <button key={entry.id} type="button" aria-label={`@${entry.handle}`} onClick={() => handles.onOpen(entry)} className={chip}>
              <XLogo className="size-[10px] shrink-0" />
              <span className="truncate">@{entry.handle}</span>
            </button>
          ))}
          {!handles.full && (
            <button type="button" aria-label={linkLabel} onClick={() => handles.onOpen(null)} className={chip}>
              <Icon path={ADD_ICON} className="size-[14px] shrink-0" />
              <span className="truncate">{linkLabel}</span>
            </button>
          )}
        </div>
      )}
    </section>
  );
}

// Settings, a page of Request: the courier the requests name (a page
// deeper), and Import, for the proof file a payer with no courier hands over.
// `onReport`: Report an issue, where the wallet server takes reports.
function SettingsList({ courier, onCourier, acceptCards, onBackup, shareCard, onShareCard, onReport = null }) {
  const box = useBox();
  return (
    <div className={`no-scrollbar min-h-0 flex-1 overflow-y-auto ${box}`}>
      <CardNotice />
      <div className="pb-2"><BackupWordsButton onClick={onBackup} /></div>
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
      {onReport && (
        <div className="border-b border-black dark:border-white">
          <PressDepth depth={0} aria-label="Report an issue" onClick={onReport} wrapperClassName="w-full" className="h-auto! w-full flex-col! items-start! gap-0! border-0! px-3.5! py-3! text-left font-normal!">
            <span className="flex w-full items-center justify-between gap-2 text-[14px] font-medium">
              Report an issue
              <Icon path={CHEVRON_RIGHT_ICON} className="size-[20px]" />
            </span>
            <span className="w-full truncate text-[12px]">Tell us what went wrong. No account needed.</span>
          </PressDepth>
        </div>
      )}
      <ThemeSetting />
    </div>
  );
}

const THEME_OPTIONS = {
  light: { label: "Light", icon: SUN_ICON, next: "dark" },
  dark: { label: "Dark", icon: MOON_ICON, next: "system" },
  system: { label: "System", icon: MONITOR_ICON, next: "light" },
};

// Cycle this browser's appearance choice (theme.js).
function ThemeSetting() {
  const [theme, setTheme] = useState(readTheme);
  const { label, icon, next } = THEME_OPTIONS[theme];
  return (
    <button type="button"
      className="flex min-h-12 w-full cursor-pointer items-center justify-between gap-2 border-b border-black px-3.5 text-left text-[14px] font-medium hover:bg-black/5 active:bg-black/10 focus-visible:outline-2 focus-visible:-outline-offset-2 dark:border-white dark:hover:bg-white/5 dark:active:bg-white/10"
      aria-label={`Appearance, ${label}. Switch to ${THEME_OPTIONS[next].label}`}
      onClick={() => {
        setTheme(next);
        saveTheme(next);
      }}
    >
      <span>Appearance</span>
      <span className="flex items-center gap-2 text-[12px] font-normal">
        <span className="opacity-75">{label}</span>
        <Icon path={icon} className="size-5 shrink-0" />
      </span>
    </button>
  );
}

// The couriers known to this browser, the current one inverted: this
// network's, any added here, and none, when each payer hands the proof
// over as a file, for Import. + puts the form to add one in the box in
// place of the list, its field focused in the tap that opens it.
function CourierList({ courier, onPick, onAdd, onBack }) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [adding, setAdding] = useState(false);
  // The URL field is a step back of its own (screen-history.js).
  useBackSteps(onBack && adding);
  const field = useRef(null);
  const box = useBox();
  const openAdd = () => {
    flushSync(() => setAdding(true));
    field.current?.focus({ preventScroll: true });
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
    <div className={`no-scrollbar min-h-0 flex-1 overflow-y-auto ${box}`}>
      {onBack && (
        <div className="flex justify-end">
          <FlatClose label={adding ? "Close the courier form" : "Close courier settings"} onClick={adding ? () => setAdding(false) : onBack} />
        </div>
      )}
      {adding ? (
        <div className="border-b border-black p-3 dark:border-white">
          <AddCourier
            inputRef={field}
            onAdd={async (url) => {
              await onAdd(url);
              setAdding(false);
            }}
          />
        </div>
      ) : (
        <>
          {courier.standard && <Row value={courier.standard} title={hostOf(courier.standard)} hint="This network's" />}
          {others.map((c) => (
            <Row key={c} value={c} title={hostOf(c)} />
          ))}
          <Row value={null} title="No courier" hint="Payers hand proofs over as files" />
          {error && <p className="px-3 py-2 text-[12px] leading-snug text-red-600 dark:text-red-400">{error}</p>}
        </>
      )}
      {(!adding || !onBack) && (
        <div className="border-b border-black last:border-b-0 dark:border-white">
          <PressDepth depth={0} onClick={adding ? () => setAdding(false) : openAdd} disabled={busy} aria-label={adding ? "Close the courier form" : "Add a courier"} wrapperClassName="w-full" className="h-12! w-full border-0! font-normal!">
            <Icon path={adding ? CLOSE_ICON : ADD_ICON} className={adding ? "size-[20px]" : "size-6"} />
          </PressDepth>
        </div>
      )}
    </div>
  );
}

// Add a courier, in the courier list's box: its URL, checked to answer as
// one before it is taken.
function AddCourier({ inputRef, onAdd }) {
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
      <FloatingLabelInput inputRef={inputRef} label="Courier URL" value={url} onChange={(value) => { setUrl(value); setError(""); }} type="url" autoComplete="off" hint={error} invalid={!!error} />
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
function GiftQr({ link, amount, claimed, onTakeBack, onClose }) {
  const [confirming, setConfirming] = useState(false);
  const { copy, status: copyStatus } = useCopyToClipboard();
  const figure = useFit(32);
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
    <BoxFrame flat view="gift">
      <div className="gift-heading relative shrink-0 px-12 pt-3 text-center tabular-nums">
        {onClose && <div className="absolute right-1 top-1"><FlatClose label="Close gift" onClick={onClose} /></div>}
        <h2>
        <span className="text-[13px]">Gift of </span>
        <span ref={figure} className="block whitespace-nowrap text-[32px] font-semibold leading-none tracking-tight">{formatBtc(amount)}</span>
        </h2>
      </div>
      <p role={status ? "alert" : "status"} className={`shrink-0 px-2 pt-2 text-center text-[12px] leading-tight ${claimed || status ? "" : "gift-hint"}`}>
        {claimed ? "This gift was already received." : status || "Anyone with this link can claim the gift."}
      </p>
      {!claimed && <div className="flex min-h-0 flex-1 flex-col justify-center">
        {/* Capped to the width inside its margins: an engine that sizes the
            square from its height (older WebKit) would otherwise draw the
            code past the right edge. */}
        <div className="gift-qr mx-4 my-2 flex aspect-square min-h-0 min-w-0 max-w-[calc(100%-2rem)] justify-center">
          <QrTile text={link} label="Copy gift QR link" onClick={copyLink} />
        </div>
        <div className="flex shrink-0 flex-wrap items-center justify-evenly px-1 py-1 text-[12px]">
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
              <TextAction icon={SHARE_ICON} onClick={share} disabled={!navigator.share}>Share</TextAction>
              {onTakeBack && <TextAction icon={RESEND_ICON} onClick={() => setConfirming(true)}>Take back</TextAction>}
            </>
          )}
        </div>
      </div>}
    </BoxFrame>
  );
}

// Whether a claim of the gift `secret` names, by the wallet `view` names,
// is taking it back: that wallet made it (its record in this browser, shared
// by every wallet opened here, names that wallet, `owner`, and, where it
// names one, the same keyfile, `instance`), or a take-back of it was started
// in this browser by that wallet (`markTakingBack`), as Activity offers for
// a restored copy of the wallet and for a record that names none. A record
// that names no wallet, or another, is not taken for this one's.
function givenBy(secret, view) {
  if (!view?.identity) return false;
  try {
    return allGifts().some((g) => {
      if (g.secret !== secret) return false;
      if (typeof g.owner === "string" && g.owner === view.identity && (typeof g.instance !== "string" || g.instance === view.instance)) return true;
      const by = givenGiftStore.takingBack(g.id);
      return !!by && by.identity === view.identity && (by.instance === null || by.instance === view.instance);
    });
  } catch {
    return false;
  }
}

// A claim of the gift `secret` names has settled: any take-back of it
// started here is over. Best effort: a marker left behind only keeps the
// take-back wording for a claim that is already over.
function takeBackSettled(secret) {
  try {
    for (const g of allGifts()) if (g.secret === secret) givenGiftStore.settleTakingBack(g.id);
  } catch {}
}

// The gift `secret` names was taken back here, its coins returned as
// `coin`: Activity then reads it Gift taken back, not Gift received, and
// that coin's row Gift returned. Best effort: a refused write only loses
// that wording.
function giftTakenBack(secret, coin) {
  try {
    for (const g of allGifts()) if (g.secret === secret) givenGiftStore.markTakenBack(g.id, coin);
  } catch {}
}

// The receiver's side of a gift, opened from the giver's link: the wallet
// screen shows at once. A browser that has a wallet keeps it, and the gift
// account is swept into it, as an ordinary payment that needs the publisher.
// With none, the landing asks first, and `create` makes the wallet and then
// sweeps. A gift link pasted or scanned into Send is swept the same way, by
// `take`, into the wallet of Send's view (`view`); one opened is swept into
// the wallet open once it has opened, and the claim is that wallet's alone.
// Either is a take-back where that wallet made the gift (`givenBy`).
// Returns the banner text, or null, and these.
// `rememberPayees`: marks the coin a gift claimed here paid, for its row.
function useGift(rememberPayees) {
  // A notice carries the gift whose claim raised it (`secret`, null for one
  // the app raises itself), so Dismiss quiets the gift of the notice on show.
  const [notice, setShown] = useState(giftLink && !freshGift ? { title: "Opening your gift", secret: giftLink.secret, outcome: false } : null);
  // The gifts whose claims are under way, and those whose notice was
  // dismissed: a claim keeps sweeping and waiting in the background, and
  // each of its steps would otherwise raise again the notice the user
  // closed. Their outcome is told once: a failure, or the gift received,
  // which a later claim of the same gift (opened again, or resumed) does not
  // raise again once dismissed. Dismissing quiets only the gift of the
  // notice dismissed (`shown`, the one the banner rendered, not whichever
  // was set last): another gift's claim, resumed beside it, still tells its
  // steps and outcome, even one set before the banner caught up.
  const running = useRef(new Set());
  const quiet = useRef(new Set());
  const told = useRef(new Set());
  // The notice set last, which the banner may not have rendered yet.
  const latest = useRef(notice);
  const put = (next) => {
    latest.current = next;
    setShown(next);
  };
  // `outcome`: the claim's outcome (received, returned, already received or
  // failed), as against a step of it.
  const show = (secret, next, outcome = false) => put(next && { ...next, secret, outcome });
  // A notice the app raises itself belongs to no claim.
  const setNotice = (next) => show(null, next);
  const dismiss = (shown) => {
    const secret = shown?.secret ?? null;
    const current = latest.current;
    const same = secret !== null && current?.secret === secret;
    // A step dismissed after the claim's outcome was set, before the banner
    // showed it: the outcome, still unseen, stays, and the gift is not
    // quieted, as that outcome was never dismissed.
    const outcomeUnseen = same && current.outcome && !shown.outcome;
    if (secret !== null && !outcomeUnseen) quiet.current.add(secret);
    // Take down the notice dismissed, or a later step of the same gift; one
    // another gift's claim set since stays.
    if (current === shown || (same && !outcomeUnseen)) put(null);
  };

  // `takingBack`: true for a take-back, false for a gift received, null to
  // decide once the claiming wallet is known: a take-back where that wallet
  // made the gift (`givenBy`).
  const take = async (secret, view = null, takingBack = false) => {
    // A claim begun anew is the user's to follow again, unless it is one
    // already under way, which only joins it.
    if (!running.current.has(secret) && !told.current.has(secret)) quiet.current.delete(secret);
    running.current.add(secret);
    const progress = (next) => {
      if (!quiet.current.has(secret)) show(secret, next);
    };
    progress({ title: takingBack ? "Taking back the gift" : "Opening your gift" });
    try {
      await opened;
      const claimer = view ?? (await wallet.getBalance()).view;
      if (takingBack === null) {
        takingBack = givenBy(secret, claimer);
        if (takingBack) progress({ title: "Taking back the gift" });
      }
      const { alreadyReceived, coin } = await wallet.claimGift(claimer, secret, (stage) =>
        stage === "saved" ? (keptLandingGift() === secret && keepLandingGift(null), giftFromLink(location.href) === secret && clearProtocolPayload(["gift"])) : progress(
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
      if (takingBack && !alreadyReceived) giftTakenBack(secret, coin);
      if (!takingBack && !alreadyReceived && typeof coin === "string" && coin) rememberPayees({ [`coin:${coin}`]: "gift" });
      takeBackSettled(secret);
      const outcome = { title: alreadyReceived ? "This gift was already received" : takingBack ? "Gift returned to your wallet" : "Gift received" };
      if (!told.current.has(secret) || !quiet.current.has(secret)) {
        quiet.current.delete(secret);
        show(secret, outcome, true);
      }
      told.current.add(secret);
      return true;
    } catch (e) {
      quiet.current.delete(secret);
      show(secret, { title: takingBack ? "Could not take back the gift" : "Gift not received", description: uiError(e, "Could not open the gift") }, true);
      return false;
    } finally {
      running.current.delete(secret);
    }
  };

  useEffect(() => {
    if (freshGift || !opened || !wallet.hasStoredWallet()) return;
    // Gift addresses are derived by WASM. Wait for the stored wallet to
    // open before deciding which pending entries belong to this network.
    opened.then(() => {
      const pending = new Set(wallet.pendingGifts());
      if (giftLink) pending.add(giftLink.secret);
      // A gift the claiming wallet made is being taken back, and says so.
      for (const secret of pending) take(secret, null, null);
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

  return [notice, setNotice, take, create, dismiss];
}

// A gift link opened where this browser holds no wallet. In a messenger's own
// browser that is probably not where the user's wallet is, and a wallet made
// there can be lost along with the gift, so nothing is made until they choose.
function GiftLanding({ secret, onCreate }) {
  const [have, setHave] = useState(false);
  // Its × (Escape, the browser's back) goes back to the choice.
  useEscapeToClose();
  useBackSteps(have);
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
    <main className="mx-auto flex min-h-dvh max-w-[400px] flex-col justify-center px-6">
      <h1 className="mb-3 text-center text-[22px] font-semibold tracking-tight">
        {status === "claimed" ? "This gift was already received" : status === "ready" ? `You've been sent ${formatBtc(gift.amount)}` : "You've been sent a gift"}
      </h1>
      {/* The answer opens under the heading, which moves up with it rather
          than jumping when it arrives. */}
      <div className="-mx-0.5">
      <AnimatePresence initial={false}>
        {status && (
          <Collapse key="answer">
            <div className="flex flex-col gap-3 px-0.5 pt-3">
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
                      <span className="fixed right-3 top-3"><FlatClose label="Close" onClick={() => setHave(false)} /></span>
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
            </div>
          </Collapse>
        )}
      </AnimatePresence>
      </div>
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

// The wallet's 12 words, read from its keyfile, in the same grid, in the
// history card in place of the history (Hold for backup reads Close while
// they show): with the encrypted backup at the courier they restore the
// wallet. The wallet file restores it without the courier. Words that cannot
// be read are said so in their place.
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
  // Focus starts on the words as they open, for a keyboard or a screen reader.
  const shown = useRef(null);
  useEffect(() => {
    let live = true;
    shown.current?.focus({ preventScroll: true });
    opened.then(() => wallet.backupWords(held)).then(
      (mnemonic) => live && setWords(mnemonic.split(" ")),
      () => live && setError("Could not read the backup words"),
    );
    return () => void (live = false);
  }, []);
  return (
    <section ref={shown} tabIndex={-1} aria-label="Your 12 backup words" className="flex flex-col gap-3 p-3 outline-none">
      <p className="text-[12px] leading-snug">These words restore this wallet from its encrypted backup. Anyone with them can spend it.</p>
      {error && <p role="alert" className="text-center text-[12px] leading-snug text-red-600 dark:text-red-400">{error}</p>}
      {words && <MnemonicInput words={words} onChange={() => {}} readOnly />}
      {fileNote && <p role="alert" className="text-center text-[12px] leading-snug text-red-600 dark:text-red-400">{fileNote}</p>}
      <div className="flex justify-end">
        <PressDepth onClick={saveFile}>Save wallet file</PressDepth>
      </div>
    </section>
  );
}

// The question a wallet restored here is asked once (tips.js,
// `RESTORE_KEY`): the X handles it linked, in one field, separated by
// commas or spaces as a pasted tip list is, each with or without its `@`
// (`typedHandles`, refused here when one is not a handle), or none. It has
// no ×: it is answered one way or the other, and an answer closes it at
// once. The page holds the answer and saves it in the wallet's turn, in the
// wallet it was given for (`answerRestore`), so nothing here waits on work
// queued in the wallet before it. `onAnswer` gets the handles, lowercase,
// or null. `unsaved`: the question itself is held by this page, not saved,
// which it says.
function RestoreHandle({ onAnswer, unsaved = false }) {
  const [typed, setTyped] = useState("");
  const [error, setError] = useState("");
  const find = () => {
    const { handles, invalid, tooMany } = typedHandles(typed);
    if (invalid.length || !handles.length) return setError(namesErrorMessage({ namesCode: "handle" }));
    if (tooMany) return setError(RESTORE_TOO_MANY);
    onAnswer(handles);
  };
  return (
    <div className="flex flex-col gap-3">
      <p className="text-[13px] leading-snug">If you linked X handles to this wallet, enter them so tips sent to them are found again. Separate several with commas or spaces.</p>
      {unsaved && <p className="text-[13px] leading-snug text-black/60 dark:text-white/60">{RESTORE_UNSAVED}</p>}
      <form onSubmit={(event) => { event.preventDefault(); find(); }}>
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
      {error && <p role="alert" className="text-center text-[13px] leading-snug text-red-600 dark:text-red-400">{error}</p>}
      <div className="flex gap-2">
        <PressDepth onClick={find}>Find my tips</PressDepth>
        <PressDepth onClick={() => onAnswer(null)}>I didn't link one</PressDepth>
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

// Activity actions sit on one line where they fit. Longer labels wrap
// without cutting off any part of an action.
function ActivityAction({ icon, label, name, onClick, disabled, primary }) {
  return (
    <PressDepth
      depth={0}
      onClick={onClick}
      disabled={disabled}
      aria-label={name}
      wrapperClassName="max-w-full"
      className={`h-auto! min-h-8 max-w-full gap-1.5! rounded-md! border-0! px-2! py-1! text-left text-[12px]! hover:bg-black/5! pointer-coarse:min-h-11 dark:hover:bg-white/10! ${primary ? "font-semibold!" : "font-normal!"}`}
    >
      <Icon path={icon} className="size-3.5 shrink-0" />
      <span className="min-w-0 break-words">{label}</span>
    </PressDepth>
  );
}

// Copy a gift's link from its row and show the clipboard result.
function CopyLinkAction({ value, disabled }) {
  const { copy, status } = useCopyToClipboard();
  return (
    <ActivityAction
      icon={status === "copied" ? CHECK_ICON : COPY_ICON}
      label={status === "copied" ? "Copied" : status === "error" ? "Failed" : "Copy link"}
      name="Gift link"
      onClick={() => copy(value)}
      disabled={disabled}
    />
  );
}

// A payment row's entry label, in the row opened: kept with this wallet's
// metadata for that entry alone (`useEntryLabels`); empty, it takes the
// label away.
// `field`: its field, which the tap that opens the form focuses.
function EntryLabelForm({ current, field, onSave, onDone }) {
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
      <FloatingLabelInput label="Label" value={value} inputRef={field} onChange={setValue} maxLength={40} autoComplete="off" hintRow={false} />
      <div className="flex justify-end gap-2">
        {current && (
          <PressDepth depth={2} onClick={() => save("")} className="h-8! text-[12px]!">
            Remove label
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

// The look of a history row's pill (`HistoryRow`): as tall as the meta
// line, a thin outline, no fill.
const PILL = "block h-[18px] whitespace-nowrap rounded-full border border-black/40 px-2.5 text-[12px] font-medium leading-[16px] dark:border-white/40";
// What a row of Pending's Waiting on others reads in, for its title and
// meta line (its amount keeps its colour).
const QUIET_TEXT = "text-black/55 dark:text-white/55";

// A history row: its title and one meta line on the left, what it is worth
// (or its state) on the right, the same height whatever the kind (`meta`
// null: the title alone, centred beside its `avatar`). A tap opens
// its `actions` in place (`open`, one row at a time) below any `notes`
// and `form`. A row with nothing to do is not tappable. The
// expansion's height animates, and the row comes into view if it opened
// below the history's edge. `compact` (Home's recent activity) is the same
// row with less padding. `pill` (`{ label, name, onClick, disabled }`):
// the next step of a row of Pending's Waiting on you, a small outlined pill
// on the right in the place of the state under the amount, pressed without
// opening the row. Opened, the row shows its own actions instead, never
// both. `quiet`: a row of Pending's Waiting on others, its title and meta
// line in grey. `below`: a line of its own under the row, shown whether or
// not the row is open (Save @handle to contacts under a tip just made).
function HistoryRow({ ref, avatar, title, meta, right, label, current, muted, open, onToggle, onPress, notes, actions, sideActions, form, pill = null, below = null, quiet = false, compact = false, inlineActions = false, actionsLabel = "Activity actions" }) {
  const li = useRef(null);
  const pillShown = Boolean(pill) && !open;
  const setRef = (el) => {
    li.current = el;
    if (typeof ref === "function") ref(el);
    else if (ref) ref.current = el;
  };
  // A row with something to say but nothing to do still opens, to say it.
  const expandable = Boolean(actions || sideActions || notes);
  // Closed, the title and meta line are a line each, cut short; opened,
  // each is shown whole, on as many lines as it takes. A meta line in text
  // is also the line's tooltip, for a row that does not open.
  const fit = open && expandable ? "whitespace-normal break-words" : "truncate";
  const content = (
    <>
      {avatar}
      <div className={`min-w-0 flex-1 ${meta === null ? "self-center" : ""}`}>
        <div className={`${fit} text-[14px] font-medium transition-opacity ${muted ? "opacity-60" : ""} ${quiet ? QUIET_TEXT : ""}`}>{title}</div>
        {meta !== null && <div title={typeof meta === "string" && meta ? meta : undefined} className={`${fit} text-[12px] transition-opacity ${muted ? "opacity-80" : ""} ${quiet ? QUIET_TEXT : ""}`}>{meta || " "}</div>}
      </div>
      {!sideActions && (pill ? (
        <div className="shrink-0 text-right tabular-nums">
          {/* With the pill on show, the line under the amount keeps its
              height, hidden, and a copy of the pill as wide as it, with no
              height, keeps its width: the row neither grows nor lets the
              pill (outside this tap target, below) cover its meta line. */}
          <div className={`transition-opacity ${muted ? "opacity-60" : ""} ${pillShown ? "[&>:last-child]:invisible" : ""}`}>{right}</div>
          {pillShown && <span aria-hidden="true" className={`${PILL} invisible h-0! overflow-hidden border-y-0`}>{pill.label}</span>}
        </div>
      ) : (
        <div className={`shrink-0 text-right tabular-nums transition-opacity ${muted ? "opacity-60" : ""}`}>{right}</div>
      ))}
    </>
  );
  // Within every box that scrolls up to the wallet's frame, so an opened
  // row's form and actions never stay under the tab bar (reveal.js).
  const reveal = (behavior = "smooth") => revealIn(li.current, li.current?.closest("main"), behavior);
  // While a part opens, the box scrolls with it frame by frame, so its
  // actions come into view as they appear rather than after; closing
  // scrolls nothing.
  const heights = useRef({});
  const follow = (part) => (latest) => {
    const height = parseFloat(latest.height);
    if (height > (heights.current[part] ?? 0)) reveal("instant");
    heights.current[part] = height || 0;
  };
  const pad = compact ? "py-2" : "py-3";
  const tap = expandable || onPress ? (
    <button
      type="button"
      onClick={() => {
        onPress?.();
        if (expandable) onToggle();
      }}
      aria-expanded={expandable ? open : undefined}
      aria-label={label}
      aria-current={current ? "true" : undefined}
      className={`flex min-w-0 w-full select-none items-start justify-between gap-3 px-3.5 ${pad} text-left outline-none focus-visible:bg-black/5 active:bg-black/5 dark:focus-visible:bg-white/10 dark:active:bg-white/10`}
      style={{ touchAction: "manipulation", WebkitTapHighlightColor: "transparent" }}
    >
      {content}
    </button>
  ) : (
    <div className={`flex items-start justify-between gap-3 px-3.5 ${pad}`}>{content}</div>
  );
  return (
    <motion.li
      ref={setRef}
      // A row's height opens as it fades in and closes as it fades out, so
      // the rows below follow it down and up instead of sliding under it.
      initial={{ opacity: 0, height: 0, overflow: "hidden" }}
      animate={{ opacity: 1, height: "auto", transition: { height: SPRING, opacity: IN }, transitionEnd: { overflow: "visible" } }}
      exit={{ opacity: 0, height: 0, overflow: "hidden", transition: { height: SPRING, opacity: OUT } }}
    >
      {/* The line under a row is inside its clip: on the row itself it
          would keep a closed row 1px tall, for the rows below to jump by
          when it is removed. */}
      {/* The row just above Waiting on others' heading has none: the
          heading draws its own (`ListHeading`). */}
      <div className={`border-b border-black/15 dark:border-white/20 [li:last-child>&]:border-b-0 [li:has(+li[data-section])>&]:border-b-0 ${sideActions ? "flex items-center" : ""}`}>
      {pill ? (
        // The pill sits over the tap target's right, beside it rather than
        // in it: a button within a button is no button.
        <div className="relative">
          {tap}
          <AnimatePresence initial={false}>
            {pillShown && (
              <motion.div key="pill" {...FADE} className={`absolute right-3.5 ${compact ? "bottom-2" : "bottom-3"} flex`}>
                <button type="button" aria-label={pill.name} onClick={pill.onClick} disabled={pill.disabled} className={`${PILL} relative before:absolute before:-inset-x-1.5 before:-inset-y-3 before:content-[''] disabled:opacity-40`}>
                  {pill.label}
                </button>
              </motion.div>
            )}
          </AnimatePresence>
        </div>
      ) : tap}
      <AnimatePresence initial={false}>
        {below && (
          <motion.div key="below"
            initial={{ height: 0, opacity: 0 }}
            animate={{ height: "auto", opacity: 1, transition: { height: SPRING, opacity: IN } }}
            exit={{ height: 0, opacity: 0, transition: { height: SPRING, opacity: OUT } }}
            style={{ overflow: "hidden" }}
          >
            {below}
          </motion.div>
        )}
      </AnimatePresence>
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
            <div className={inlineActions ? "flex flex-col gap-2 px-3.5 pb-2" : "flex flex-col gap-2 border-t border-dotted border-black p-3 dark:border-white"}>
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
                    // The gap under the form is inside it (the padding below),
                    // so it opens and closes with the form instead of coming
                    // and going at once with the element.
                    className="-mb-2"
                  >
                    {/* Padding inside the clip, so the field's ring is not cut. */}
                    <div className="p-0.5 pb-2.5">{form}</div>
                  </motion.div>
                )}
              </AnimatePresence>
              {actions && (inlineActions ? (
                <div role="group" aria-label={actionsLabel} className="flex flex-wrap items-center gap-x-1">{actions}</div>
              ) : <div className="flex gap-2">{actions}</div>)}
            </div>
          </motion.div>
        )}
      </AnimatePresence>
      </div>
    </motion.li>
  );
}

// Under a tip's row in Activity, for its handle not saved: a quiet "Save
// @handle to contacts" with the person-add icon, and a small × that
// dismisses the outcome's whole offer. A save that failed reads its reason
// in its place, with Retry. It starts where the row's actions do (the
// inline actions group's padding), its × at the right.
function TipSaveLine({ shown, error, onSave, onDismiss }) {
  const label = `Save @${shown} to contacts`;
  return (
    <div role="group" aria-label={label} className="flex items-center gap-2 pb-2 pl-3.5 pr-3">
      {error ? (
        <p role="alert" className="min-w-0 flex-1 text-[12px] leading-snug text-red-600 dark:text-red-400">Could not save @{shown} to contacts. {error}</p>
      ) : (
        <div className="min-w-0 flex-1">
          <TextAction icon={PERSON_ADD_ICON} onClick={onSave}>{label}</TextAction>
        </div>
      )}
      {error && <PressDepth depth={2} onClick={onSave} className="h-8! shrink-0 text-[12px]!">Retry</PressDepth>}
      <PressDepth depth={0} aria-label="Dismiss save to contacts" onClick={onDismiss} className="h-8! w-8! shrink-0 border-0! px-0!">
        <Icon path={CLOSE_ICON} className="size-[12px]" />
      </PressDepth>
    </div>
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
    actions: <ActivityAction icon={QR_ICON} label="Show QR" name="Show this request" onClick={onShow} />,
  };
}

// The ask of the faucet, among the history, until its payment shows there
// instead: Queued once the faucet has it, and Not queued, with why and
// Retry, when it never got there. Queued asks and recovery requests stay
// retryable: the faucet can lose an unpaid queue or stop proof delivery.
// A queued ask whose payment has not arrived after a few minutes reads
// No payment yet rather than Queued, so a stalled ask does not look fine;
// a welcome the faucet says it still holds in its queue, to pay in a
// batch, waits longer and says so (`faucetAskHeld`).
// What the state means is in the expansion, above Retry. A row with nothing
// to retry opens only where it has something to say that its state on the
// right does not: why it failed, or why this browser cannot submit.
// Whether it can be retried, and how, is `faucetAskState`'s, as Pending's
// is. `pill`: listed under Waiting on you, where Retry or Ask again is the
// row's pill.
function useFaucetRow(entry, { busy, welcomeAvailable, coordinationAvailable, pill = false, onRetry }) {
  const failed = entry.state === "failed";
  const recovering = entry.state === "recovering";
  const queued = entry.state === "queued";
  useFaucetStalled([entry]);
  const stalled = faucetAskStalled(entry);
  const { interrupted, restart, retryable } = faucetAskState(entry, { busy, welcomeAvailable, coordinationAvailable });
  const state = !coordinationAvailable && entry.state === "asked" ? "Submission unavailable" : restart ? (entry.claim ? "Claim not finished" : "Sign-in not finished") : interrupted ? "Check request" : failed ? "Not queued" : recovering ? "Recovery requested" : stalled ? "No payment yet" : entry.state === "queued" ? "Queued" : "Asking…";
  const note = "text-[12px] leading-snug";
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
        {queued && <span className={note}>{stalled ? "The payment hasn't arrived yet. Retry to ask the faucet again." : faucetAskHeld(entry) ? "Welcomes are paid in batches and can take up to about 15 minutes. Retry if it does not arrive; an earlier payment may still arrive." : "Retry if the payment does not arrive; an earlier payment may still arrive."}</span>}
      </>
    ),
    actions: retryable ? <ActivityAction icon={RESEND_ICON} label={restart ? "Ask again" : "Retry"} onClick={onRetry} disabled={busy} /> : null,
    pill: pill && retryable ? { label: restart ? "Ask again" : "Retry", name: restart ? "Ask the faucet again" : "Retry the faucet request", onClick: onRetry, disabled: busy } : null,
  };
}

// A request between this wallet and a contact, among the history, with how it
// ended: a request sent reads "You asked <Name>" (Cancel while open, once the
// contact has accepted: no `onCancel` while it is pending) and a
// request received "<Name> requests" (Pay, or Decline, which tells them, while
// open). One that ended unpaid is greyed and says so, with nothing to do: it
// stays in the history as the record of how it ended. One that was paid
// keeps its row too, marked Paid, with nothing to do, beside the payment
// that paid it, which its opened row names where it is plainly the
// request's (`payment`, a row of the history).
function contactRequestRow(row, { onPay, onDecline, onCancel, payment = null }) {
  const amount = row.amount ? formatBtc(row.amount) : "Any amount";
  const actions = row.muted || row.state !== "open" ? null : row.kind === "sent" ? (
    onCancel && <ActivityAction icon={CLOSE_ICON} label="Cancel request" name={`Cancel the request for ${amount}`} onClick={onCancel} />
  ) : (
    <>
      <ActivityAction icon={CLOSE_ICON} label="Decline" name="Decline this request" onClick={onDecline} />
      {row.request && <ActivityAction icon={SEND_ICON} label="Pay" name="Pay this request" onClick={onPay} primary />}
    </>
  );
  return {
    title: requestTitle(row),
    meta: [timeAgo(row.created), requestMeta(row)].filter(Boolean).join(" · "),
    muted: row.muted,
    right: (
      <>
        {amountOf(amount, row.muted ? "line-through" : "")}
        {subOf(<Swap id={row.label}>{row.label}</Swap>)}
      </>
    ),
    notes: paidByNote(payment),
    actions,
  };
}

// What a paid request's opened row says of the payment that paid it, where
// that is known: one this wallet sent, or one that came in.
function paidByNote(payment) {
  if (!payment) return null;
  const when = payment.created ? timeAgo(payment.created) : null;
  return (
    <span className="text-[12px] leading-snug">
      Paid by {payment.direction === "INCOMING" ? "their" : "your"} payment of {formatBtc(payment.amount)}{when ? `, ${when}` : ""}.
    </span>
  );
}

// A tap on the row opens it, as any row's does; its link is copied only by
// Copy link there, beside Cancel request, so opening the row to cancel
// copies nothing.
function SentRequestHistoryRow({ row, onCancel, payment = null, ...common }) {
  const present = useIsPresent();
  const request = present && row.state === "open" ? row.request : null;
  const offered = useOffered(request);
  const { copy, status } = useCopyToClipboard();
  const details = contactRequestRow(row, { onCancel, payment });
  const copyLink = request && (
    <ActivityAction
      icon={status === "copied" ? CHECK_ICON : COPY_ICON}
      label={status === "copied" ? "Copied" : status === "error" ? "Failed" : "Copy link"}
      name="Copy the request link"
      onClick={() => handOut(request, offered, checked => copy(payUrl(request), offered, checked))}
    />
  );
  return (
    <HistoryRow {...common} {...details}
      actions={copyLink || details.actions ? <>{copyLink}{details.actions}</> : null} />
  );
}

// A request from someone who is no contact yet, carried by an introduction to
// this wallet's public card: "Payment request", open until it is paid (a
// row of its own then says so, `paidIntroducedRow`) or dismissed. Pay opens Send with the
// request, which pays it without making them a contact, as a contact's
// request is paid; Add contact names them, and the form it opens adds them,
// or adds them and opens Send with the request (Add and pay). Dismiss
// deletes the introduction, with every request it carried, and tells them
// nothing: it names the requests the row was shown with, and the wallet
// refuses, deleting nothing, if another has arrived since, so the row is
// read again (every contact action refreshes) for the user to decide again.
function introducedRow({ introduction, request }, { onAdding, onPay, onDismiss }) {
  const amount = request.amount ? formatBtc(request.amount) : "Any amount";
  const more = introduction.requests.length - 1;
  return {
    title: "Payment request",
    meta: [timeAgoAt(request.timestamp), request.memo, shortAddress(introduction.mailbox)].filter(Boolean).join(" · "),
    right: (
      <>
        {amountOf(amount)}
        {subOf("Open")}
      </>
    ),
    notes: (
      <span className="text-[12px] leading-snug">
        Someone with the card <span className="tabular-nums">{shortAddress(introduction.mailbox)}</span> is not a contact. Pay them as they are, or add them as a contact, which trusts that card.
        {more > 0 ? ` Dismiss also removes their ${more} other request${more === 1 ? "" : "s"}.` : ""}
      </span>
    ),
    actions: (
      <>
        <ActivityAction icon={CLOSE_ICON} label="Dismiss" name="Dismiss this request" onClick={onDismiss} />
        <ActivityAction icon={ADD_ICON} label="Add contact" name="Add them as a contact" onClick={onAdding} />
        <ActivityAction icon={SEND_ICON} label="Pay" name="Pay this request" onClick={onPay} primary />
      </>
    ),
  };
}

// A request an introduction carried that this wallet paid: "Payment
// request", its amount and Paid, with nothing to do, beside the payment
// that paid it. It stays once its introduction is dismissed as settled,
// from the wallet's record of it, and is not removed. Opened, it names the
// payment that paid it (`payment`, a row of the history), where one did.
function paidIntroducedRow(item, payment) {
  const amount = item.amount ? formatBtc(item.amount) : "Any amount";
  return {
    title: "Payment request",
    meta: [timeAgo(item.created), item.memo, shortAddress(item.card)].filter(Boolean).join(" · "),
    right: (
      <>
        {amountOf(amount)}
        {subOf("Paid")}
      </>
    ),
    notes: paidByNote(payment),
  };
}

// A failed incoming payment (`failed_incoming`), as `glass wallet receive`
// reports it.
function failedIncomingRow(row) {
  return {
    title: "Incoming payment failed",
    meta: "The sender can send it again",
    right: (
      <>
        {amountOf(formatBtc(row.amount))}
        {subOf("Failed", "text-red-600 dark:text-red-400")}
      </>
    ),
    notes: (
      <span className="text-[12px] leading-snug">
        Its sigil is not the first valid entry under its nullifier, so it was not credited. The sender can send it again.
      </span>
    ),
  };
}

// A claimed tip whose payout the tip service is still making
// (`arrivingTip`, tips.js `arrivingTipRows`): shown until the wallet
// credits it, when the received tip's own row takes its place.
function arrivingTipRow(row) {
  return {
    title: receivedTipLabel(row.arrivingTip),
    // When it was sent, where the claim's listing said so.
    meta: [row.arrivingTip.sent && timeAgo(row.arrivingTip.sent), ARRIVING_TIP].filter(Boolean).join(" · "),
    right: (
      <>
        {amountOf(`+${formatBtc(row.amount)}`, "text-green-700 dark:text-[#4caf50]")}
        {subOf(CLAIM_ROW_STATES.arriving)}
      </>
    ),
    notes: <span className="text-[12px] leading-snug">{ARRIVING_TIP_NOTE}</span>,
  };
}

// The time an Activity row shows for a transfer: a claimed tip's sent time
// where it is kept (tips.js, `receivedTipSent`), else its own `created`.
function shownTime(tx) {
  return tx.receivedTip?.sent ?? tx.created ?? null;
}

// Add the sender of an introduced request as a contact under a name: Add
// contact only, or Add and pay, which adds them and opens Send with the
// request. `field`: its name field, which the tap that opens the form
// focuses.
function IntroducedForm({ contacts, field, onAdd, onDone }) {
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
    // Saved, the form is closed by `onAdd` (History), and only while it is
    // still the form the user has open. Refused, the error is this form's:
    // closed meanwhile, it is unmounted and shows it nowhere.
    onAdd(value, pay).catch((e) => {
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
        <PressDepth depth={2} onClick={() => add(true)} disabled={busy} className="h-8! text-[12px]!">
          Add and pay
        </PressDepth>
        <PressDepth depth={2} type="submit" disabled={busy} className="h-8! text-[12px]!">
          Add contact
        </PressDepth>
      </div>
    </form>
  );
}

// A row of the history that the hook-free builders above do not cover, as a
// component so a faucet row can follow the stalled clock.
function FaucetHistoryRow({ ref, entry, context, ...row }) {
  return <HistoryRow ref={ref} {...useFaucetRow(entry, context)} {...row} />;
}

// The claim of tips sent to an X handle (`/#claim`, or Link your X account
// on Contacts): one Sign in with X, then the tips the service held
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

// Activity's rows: the payments and tips this tab is still handing to the
// wallet first (`sending`, `sendingRows`: the newest of all, in the order
// they were sent), then queued payments, newest first, then the wallet's
// history with the requests asked and sent to this wallet among it by time
// (the transfers kept in their order). One payment, one row: a request of
// this wallet's own that was paid is the payment's row, and the transfer
// that funds a gift is the gift's (a queued payment being sent is left out
// of `queued` by the caller: it is its sending row's).
function historyRows({ sending = [], transfers: paying, queued, gifts, giftFunding = {}, givingGifts = new Set(), unsentGifts = new Set(), takingBackGifts = new Set(), walletIdentity = null, walletInstance = null, requests, requestStatus = {}, contactRows, introduced = [], paidIntroduced = [], failedIncoming = [], arrivingTips = [], contacts = [], paidRequests }) {
  const waiting = [...queued].reverse().map((q) => ({
    id: q.id,
    direction: "OUTGOING",
    amount: q.amount,
    status: "QUEUED",
    created: q.created,
    queued: q,
    queuedTo: contacts.find((c) => c.card === q.address)?.name,
  }));
  // A gift made on another network (before a restart of this one) keeps its
  // row, but its link is not offered: opened here it names another address
  // than the one the gift was paid to.
  // Before the wasm is in, where a gift was made cannot be told
  // (`undefined`): its row offers its link greyed, since on another network
  // it names an address nothing was paid to.
  const given = [...gifts].reverse().map((g) => {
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
    // A payment the publisher does not hold yet (made while it could not be
    // reached) is still being sent: until it is, its coin cannot reach the
    // courier, and a take-back would wait on it.
    const giving = givingGifts.has(g.address) || unsentGifts.has(g.address) || funding?.confirmation === "pending";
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
      giftGiving: giving,
      giftTakenBack: g.status === "claimed" && !!givenGiftStore.takenBack(g.id),
      canTakeBack: here === true && funded && !giving && g.status !== "claimed" && !!walletIdentity &&
        (g.owner ? g.owner === walletIdentity : said === true || !!funding),
    };
  });
  const asked = new Map(requests.filter((entry) => !entry.faucet && requestStatus[entry.request]?.status === "paid").map((entry) => [entry.address, entry]));
  // The coins gifts taken back here returned, each read Gift returned:
  // from the markers, so a coin's row keeps it once its gift's row is gone.
  const returned = givenGiftStore.returnedCoins();
  // The payments that paid requests introductions carried.
  const introducedPayments = new Set(paidIntroduced.flatMap((item) => item.payments));
  const transfers = paying
    .filter((t) => !(t.direction === "OUTGOING" && gifts.some((g) => g.address === t.counterparty)))
    .map((t) => (paidRequests[t.id] ? { ...t, paidRequest: paidRequests[t.id] } : t.direction === "INCOMING" && asked.has(t.counterparty) ? { ...t, ownRequest: asked.get(t.counterparty) } : t))
    .map((t) => (t.direction === "OUTGOING" && introducedPayments.has(t.id) ? { ...t, paidIntroduced: true } : t))
    .map((t) => (t.direction === "INCOMING" && t.coin && returned.has(t.coin) ? { ...t, giftReturned: true } : t));
  const rows = [...transfers];
  const merged = new Set(transfers.filter((t) => t.ownRequest).map((t) => t.ownRequest.request));
  for (const row of [
    ...requests.filter((entry) => !merged.has(entry.request) && !retiredOpen(entry, requestStatus[entry.request])).map((entry) => ({
      id: entry.faucet ? JSON.stringify(["faucet", entry.attempt ?? null, entry.request, entry.created]) : entry.request,
      created: entry.created, asked: entry,
    })),
    ...contactRows.map((entry) => ({ id: entry.id, created: entry.created, contactRequest: entry })),
    // Keyed by who sent it and what: two introductions may carry the same
    // signed request. A time the courier gave that is none sorts it last.
    ...introduced.map((item) => ({ id: `introduced:${item.introduction.mailbox}:${item.request.hash}`, created: isoTime(item.request.timestamp) ?? new Date(0).toISOString(), introduced: item })),
    ...paidIntroduced.map((item) => ({ id: item.id, created: item.created, introducedPaid: item })),
    ...given,
  ]) {
    const at = rows.findIndex((t) => t.created && t.created < row.created);
    rows.splice(at < 0 ? rows.length : at, 0, row);
  }
  // Failed incoming payments and tips arriving carry no time: first, with
  // the queued ones.
  return [...sending, ...waiting, ...arrivingTips, ...failedIncoming.map((f) => ({ ...f, failedIncoming: true })), ...rows];
}

// Activity's rows (`historyRows`), as `filter`, `types` and `query` leave
// them. A tap opens a row's actions; one row at a time. `filter`: which of
// Activity's segments lists rows (`activityKind`), "all" for every row;
// `types`, under Sent, Received and Pending, the types of row it lists
// (`activityRowTypes`), a row of any type of any of them, none for every
// type; `query`,
// what Activity's search matches
// (`activityMatches`). Home's preview (`compact`) lists every row.
// `below`: what a row shows under it, by its transfer (`HistoryRow`).
function History({ compact = false, below = null, filter = "all", types = [], query = "", onLinkX = null, history, pendingContext = {}, transfers: paying, requestStatus = {}, contacts = [], price, nameOf, entryLabels = {}, onEntryLabel, contactOf, payAgainOf, contactCards, acceptCards = true, pendingContacts = new Set(), onAddContact, faucetBusy, welcomeAvailable, coordinationAvailable, onPay, onAcceptIntroduction, onDismissIntroduction, onResend, onTakeBackGift, onShowRequest, onDismissRequested, onCancelRequested, onRetryFaucet, onUnlockWithdrawals, onTakeBack, profiles = {} }) {
  const [openId, setOpenId] = useState(null);
  const [naming, setNamingShown] = useState(null);
  // The form open in a row: an introduction's Add or a payment's label.
  // Each opening or closing of such a form, as the user made it, so an add
  // still saving can ask whether its form is still the one asked for:
  // Cancel, closing or opening a row and another segment each make a new
  // one, a refresh that drops the row (the introduction accepted) none.
  // Leaving Activity makes none either: an Add and pay saved meanwhile
  // still opens Send.
  const namingNow = useRef({ id: null });
  const setNaming = (id) => {
    namingNow.current = { id };
    setNamingShown(id);
  };
  // A form's field, focused in the tap that opens it, keyboard and all
  // (iOS raises the keyboard only for a focus within the tap).
  const nameField = useRef(null);
  const openName = (id) => {
    flushSync(() => setNaming(id));
    if (id) nameField.current?.focus({ preventScroll: true });
  };
  // A gift row asks before moving its coins.
  const [confirming, setConfirming] = useState(null);
  // A row opened under one segment is closed under the next, as are its
  // name form and confirmation: set again during the render that changes
  // `filter`, so the next segment never shows it open.
  const [segment, setSegment] = useState(filter);
  if (segment !== filter) {
    setSegment(filter);
    setOpenId(null);
    setNaming(null);
    setConfirming(null);
  }
  const landing = paying.some((t) => t.direction === "OUTGOING" && t.status === "PENDING");
  const toggle = (id) => () => {
    setNaming(null);
    setConfirming(null);
    setOpenId((now) => (now === id ? null : id));
  };
  // What a row shows, for the search to match: its label, whom it names,
  // its X handles, its memo, its entry label, its amount and its address.
  // A payment row's entry label, if it has one.
  const entryLabelOf = (tx) => {
    const text = entryLabels?.[entryKey(tx)];
    return typeof text === "string" && text ? text : undefined;
  };
  const searchFields = (tx) => {
    if (tx.asked) return {
      texts: [tx.asked.faucet ? "Asked Faucet" : requestStatus[tx.asked.request]?.status === "paid" ? "Request paid" : "You requested", tx.asked.memo],
      amount: tx.asked.amount ?? null, addresses: [tx.asked.address],
    };
    if (tx.contactRequest) {
      const entry = tx.contactRequest;
      return { texts: [requestTitle(entry), entry.name, requestMeta(entry), entry.label], amount: entry.amount, addresses: [entry.address, entry.mailbox] };
    }
    if (tx.introduced) {
      const { introduction, request } = tx.introduced;
      return { texts: ["Payment request", request.memo], amount: request.amount ?? null, addresses: [introduction.mailbox, request.mailbox] };
    }
    if (tx.failedIncoming) return { texts: ["Incoming payment failed"], amount: tx.amount, addresses: [tx.counterparty] };
    if (tx.sending) return { texts: [sendingRowLabel(tx), tx.memo, tx.tip && `@${tx.tip.handle}`], amount: tx.amount, addresses: [tx.sending.address] };
    if (tx.arrivingTip) return { texts: [receivedTipLabel(tx.arrivingTip), ARRIVING_TIP, tx.arrivingTip.handle && `@${tx.arrivingTip.handle}`], amount: tx.amount, addresses: [] };
    if (tx.introducedPaid) {
      const item = tx.introducedPaid;
      return { texts: ["Payment request", "Paid", item.memo], amount: item.amount, addresses: [item.card, item.mailbox] };
    }
    const handles = [tx.tip?.handle, tx.receivedTip?.handle].filter(Boolean).map((handle) => `@${handle}`);
    return {
      texts: [historyLabel(tx, nameOf), tx.queuedTo, tx.gift || tx.queued ? undefined : nameOf(tx), ...handles, historyDescription(tx), tx.memo, tx.paidRequest?.name, entryLabelOf(tx)],
      amount: tx.amount,
      addresses: [tx.counterparty, tx.recipientMailbox, tx.queued?.address, tx.gift?.address, tx.withdrawal?.address],
    };
  };
  // The payment of the history that paid a request, of those named by
  // `ids` (every payment to it, listed here or not): only where `ids` names
  // one alone, and that one is listed; with several, none is named, since
  // the one listed may be a later payment to the same mailbox.
  const paymentOf = (ids) => (ids.length === 1 ? history.find((t) => t.direction && t.id === ids[0]) ?? null : null);
  // Pending: the rows waiting on you, then those waiting on others
  // (`pendingRows`), each group under its heading (`headed`).
  const pending = filter === "pending" ? pendingRows(history, pendingContext) : null;
  const inSegment = pending ? [...pending.you, ...pending.others] : filter === "all" ? history : history.filter((tx) => activityKind(tx) === filter);
  const typed = inSegment.filter((tx) => activityTyped(tx, types, contactOf));
  const searched = query.trim() ? typed.filter((tx) => activityMatches(searchFields(tx), query)) : typed;
  const shown = compact ? history.slice(0, 3) : searched;
  const groupOf = (tx) => (pending && !compact ? pendingGroup(tx, pendingContext) : null);
  const headed = (rendered) => rendered.flatMap((element, i) => {
    const group = groupOf(shown[i]);
    return group && (i === 0 || groupOf(shown[i - 1]) !== group)
      ? [<ListHeading key={`heading-${group}`} group={group} first={i === 0} />, element] : [element];
  });
  // A type chosen that lists nothing here says so, of that type: every type
  // is on offer whether or not any row is of it (`activityChips`).
  const segmentEmpty = ACTIVITY_FILTERS.find((f) => f.value === filter);
  const typeNames = types.map((type) => ACTIVITY_CHIPS.find((chip) => chip.value === type)?.label).filter(Boolean);
  // Received showing nothing, on all types or X tips alone, with no handle
  // linked: the sign-in that links one (`onLinkX`).
  const tipsOnly = types.length === 1 && types[0] === "tips";
  const linkPrompt = !compact && !shown.length && !query.trim() && filter === "received" && (!types.length || tipsOnly) && onLinkX;
  const empty = !compact && !shown.length && (query.trim() ? `No activity matches “${query.trim()}”`
    : linkPrompt && tipsOnly ? "No tips received yet"
    : typeNames.length && segmentEmpty?.emptyTyped ? `${segmentEmpty.emptyTyped} under ${typeNames.join(" or ")}` : segmentEmpty?.empty);
  return (
    <section>
      {/* A filter that leaves nothing: the rows fade out before its line
          fades in, and the line before the rows, so the two never show
          together and neither is pushed about by the other. */}
      <AnimatePresence initial={false} mode="wait">
        {empty ? (
          <motion.div key={empty} {...FADE}>
            <EmptyState icon={HISTORY_ICON} action={linkPrompt && (
              <PressDepth onClick={onLinkX} className="h-10! gap-2!">
                <XLogo className="size-[14px]" />
                Link your X account
              </PressDepth>
            )}>{empty}</EmptyState>
          </motion.div>
        ) : (
          <motion.ul key="rows" {...FADE} className="relative">
            <AnimatePresence initial={false}>
              {headed(shown.map((tx) => {
                // Under Pending's Waiting on others, a row's title and meta
                // line are quieter (`quiet`).
                const common = { compact, inlineActions: true, open: openId === tx.id, onToggle: toggle(tx.id), quiet: groupOf(tx) === "others" };
                // Under Pending's Waiting on you, a row's next step is a pill
                // on its right, pressed without opening it (`pill`); a
                // request's are in its opened row alone.
                const pill = groupOf(tx) === "you";
                if (tx.asked?.faucet) {
                  const context = { busy: faucetBusy, welcomeAvailable, coordinationAvailable, pill, onRetry: () => onRetryFaucet(tx.asked) };
                  return <FaucetHistoryRow key={tx.id} {...common} entry={tx.asked} context={context} />;
                }
                if (tx.asked) return <HistoryRow key={tx.id} {...common} {...requestRow(tx.asked, { status: requestStatus[tx.asked.request], onShow: () => onShowRequest(tx.asked) })} />;
                if (tx.contactRequest) {
                  const entry = tx.contactRequest;
                  const payment = paymentOf(entry.payment ? [entry.payment] : []);
                  if (entry.kind === "sent") return <SentRequestHistoryRow key={tx.id} {...common} row={entry} payment={payment}
                    onCancel={pendingContacts.has(entry.contact) ? null : () => onCancelRequested(entry)} />;
                  return <HistoryRow key={tx.id} {...common} {...contactRequestRow(entry, { payment, onPay: () => onPay(entry.request, { requireUnpaid: true, listed: { received: { contact: entry.contact, hash: entry.hash } } }), onDecline: () => onDismissRequested(entry) })} />;
                }
                if (tx.failedIncoming) return <HistoryRow key={tx.id} {...common} {...failedIncomingRow(tx)} />;
                if (tx.arrivingTip) return <HistoryRow key={tx.id} {...common} {...arrivingTipRow(tx)} />;
                if (tx.introducedPaid) return <HistoryRow key={tx.id} {...common} {...paidIntroducedRow(tx.introducedPaid, paymentOf(tx.introducedPaid.payments))} />;
                if (tx.introduced) {
                  const { introduction, request } = tx.introduced;
                  const adding = naming === tx.id;
                  return (
                    <HistoryRow
                      key={tx.id}
                      {...common}
                      {...introducedRow(tx.introduced, {
                        onAdding: () => openName(adding ? null : tx.id),
                        onPay: () => onPay(request.request, { requireUnpaid: true, listed: { introduced: { card: introduction.mailbox, hash: request.hash } } }),
                        onDismiss: () => onDismissIntroduction(introduction),
                      })}
                      form={adding ? <IntroducedForm contacts={contacts} field={nameField} onAdd={(name, pay) => {
                        const asked = namingNow.current;
                        const still = () => namingNow.current === asked;
                        return onAcceptIntroduction(introduction, request, name, pay, still).then(() => {
                          if (still()) setNaming(null);
                        });
                      }} onDone={() => setNaming(null)} /> : null}
                    />
                  );
                }
                const incoming = tx.direction === "INCOMING";
                // Only a payment to a contact's card is paid again, at the card
                // that contact holds now.
                const again = !incoming && !tx.withdrawal ? payAgainOf(tx) : undefined;
                // A payment row with an entry key (`entryKey`) takes a label
                // of its own, Add label or Edit label in its actions.
                const labelKey = entryKey(tx);
                const entryLabel = entryLabelOf(tx);
                const labelAction = labelKey && <ActivityAction key="label" icon={EDIT_ICON} label={entryLabel ? "Edit label" : "Add label"} onClick={() => openName(tx.id)} />;
                const confirmingGift = confirming?.id === tx.id ? confirming.action : null;
                let actions = null;
                let rowPill = null;
                if (tx.sending) {
                  // A send still with the wallet has no transfer to act on
                  // yet: nothing to open (its proof, the explorer, Pay again
                  // and Take back come with the wallet's own row).
                } else if (tx.queued) {
                  actions = <ActivityAction icon={RESEND_ICON} label="Send again" onClick={() => onResend(tx.queued)} disabled={landing} />;
                  if (pill) rowPill = { label: "Send again", name: `Send ${formatBtc(tx.amount)}${tx.queuedTo ? ` to ${tx.queuedTo}` : ""} again`, onClick: () => onResend(tx.queued), disabled: landing };
                } else if (tx.gift) {
                  // One the wallet never funded has no link to share. One with
                  // neither its link, Take back nor a label to offer has
                  // nothing to open.
                  const received = tx.gift.status === "claimed" || tx.giftHere === false;
                  const unverified = tx.giftHere === undefined && !tx.giftRefused;
                  const linked = !received && !tx.giftRefused && tx.giftFunded;
                  actions = confirmingGift === "takeBack" && tx.canTakeBack ? (
                    <>
                      <ActivityAction icon={CLOSE_ICON} label="Cancel" onClick={() => setConfirming(null)} />
                      <ActivityAction icon={RESEND_ICON} label="Confirm take back" primary onClick={() => {
                        setConfirming(null);
                        onTakeBackGift(tx.gift);
                      }} />
                    </>
                  ) : linked || tx.canTakeBack || labelAction ? (
                    <>
                      {linked && <CopyLinkAction value={giftUrl(tx.gift.secret)} disabled={unverified || tx.giftTakingBack} />}
                      {tx.canTakeBack && (
                        <ActivityAction icon={RESEND_ICON} label="Take back" disabled={tx.giftTakingBack} onClick={() => setConfirming({ id: tx.id, action: "takeBack" })} />
                      )}
                      {labelAction}
                    </>
                  ) : null;
                } else {
                  const explorer = tx.nullifier && <ActivityAction key="explorer" icon={EXPLORE_ICON} label="Explorer" name="This payment's sigil in the explorer" onClick={() => location.assign(`/explorer#${tx.nullifier}`)} />;
                  if (incoming) {
                    // The sender's sigil: the explorer's block that carries it,
                    // and its DA transaction once a node located it (only where
                    // the block carries one publication). Who sent it stays unknown.
                    // A payer that attached a card can be added as a contact, where
                    // cards are accepted.
                    const list = [
                      tx.anchor && <ActivityAction key="sigil" icon={EXPLORE_ICON} label="Sigil" name="The sender's sigil in the explorer" onClick={() => location.assign(`/explorer#block=${tx.anchor}${tx.txid ? `&tx=${tx.txid}` : ""}`)} />,
                      acceptCards && tx.payerCard && !contactCards.has(tx.payerCard) && <ActivityAction key="add" icon={PERSON_ICON} label="Add as contact" onClick={() => onAddContact(tx.payerCard)} />,
                      labelAction,
                    ].filter(Boolean);
                    actions = list.length ? list : null;
                  } else {
                    const list = [
                      explorer,
                      again && <ActivityAction key="again" icon={RESEND_ICON} label="Pay again" onClick={() => onPay(again.card)} />,
                      // Only the payer hands a proof on.
                      // A payment to the Lightning payout service carries its
                      // instructions as the coin's note, which no file handoff
                      // carries: it is handed over through the courier alone.
                      !tx.withdrawal && !tx.lightning && <ProofAction key={`proof-${tx.coin}`} id={tx.id} ready={tx.status === "COMPLETED"} handOver={tx.courier === null} />,
                      labelAction,
                      tx.withdrawal?.needsToken && <ActivityAction key="unlock" icon={UNLOCK_ICON} label="Unlock" onClick={() => onUnlockWithdrawals(tx)} />,
                      // An escrowed tip can be taken back, that tip alone; while
                      // its own payment is landing there is nothing to take back
                      // yet, which its note says.
                      tipRevocable(tx.tip) && <ActivityAction key="take-back" icon={RESEND_ICON} label="Take back" name={`Take back the tip to @${tx.tip.handle}`} onClick={() => { setOpenId(null); onTakeBack(tx.tip.handle, tx.tip.escrow); }} disabled={tx.status === "PENDING"} />,
                    ].filter(Boolean);
                    actions = list.length ? list : null;
                    // A withdrawal waits on you only for its post.
                    if (pill && tx.withdrawal?.needsToken) rowPill = { label: "Unlock", name: "Unlock this withdrawal", onClick: () => onUnlockWithdrawals(tx) };
                  }
                }
                const right = (
                  <>
                    {amountOf(
                      <>
                        {/* A gift counts as sent once its payment left the wallet. */}
                        {tx.gift && !tx.giftFunded ? "" : incoming ? "+" : "-"}
                        {formatBtc(tx.amount)}
                      </>,
                      tx.queued || (tx.gift && !tx.giftFunded) ? "" : incoming ? "text-green-700 dark:text-[#4caf50]" : "text-red-600 dark:text-[#f44336]",
                    )}
                    {subOf(formatUsd(tx.amount, price))}
                  </>
                );
                const label = historyLabel(tx, nameOf);
                const desc = historyDescription(tx);
                return (
                  <HistoryRow
                    // A payment this tab sent is drawn under the key its
                    // sending row had (`rowKey`, `sendingView`), so the row
                    // that showed it being sent is updated in place.
                    key={tx.rowKey ?? tx.id}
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
                    // Not sent yet: dimmed beside the payments that were.
                    muted={!!tx.queued || (!!tx.gift && !tx.giftFunded)}
                    title={<Swap id={label}>{label}</Swap>}
                    // A claimed tip shows when it was sent, where that is
                    // kept (`receivedTip.sent`), not when it was claimed;
                    // it stays placed by its arrival.
                    // Its entry label goes first, before the time.
                    meta={[entryLabel, shownTime(tx) && timeAgo(shownTime(tx)), desc, tx.tip && tipExpiry(tx.tip)].filter(Boolean).join(" · ")}
                    right={right}
                    notes={
                      tx.queued && landing ? <p className="text-[12px] leading-snug">The last payment is still landing</p>
                        : tipRevocable(tx.tip) && tx.status === "PENDING" ? <p className="text-[12px] leading-snug">The tip is still landing</p>
                        : confirmingGift === "takeBack" && tx.canTakeBack ? <p className="text-[12px] leading-snug">Move this gift back to your wallet if it is still unclaimed.</p>
                        : null
                    }
                    actions={actions}
                    pill={rowPill}
                    below={below?.(tx) ?? null}
                    form={naming === tx.id && labelKey && <EntryLabelForm current={entryLabel} field={nameField} onSave={(text) => onEntryLabel(labelKey, text)} onDone={() => setNaming(null)} />}
                  />
                );
              }))}
            </AnimatePresence>
          </motion.ul>
        )}
      </AnimatePresence>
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
  // The tip list saved in this browser, open over the wallet (`TipBatch`)
  // to send, resume or clear: from Send to multiple recipients, or from a
  // failure of the tips a send made. Its calls are those of the wallet
  // `view` names; the profile lookup names no wallet.
  const [tipBatch, setTipBatch] = useState(null);
  const activeTipBatch = tipBatch?.generation === renderedGeneration ? tipBatch : null;
  // The wallet generation a tip was last sent in while the page is open:
  // a tip sent in the wallet shown offers linking an X handle
  // (`tipLinkPrompt`) until that offer is dismissed for good; another
  // wallet shown since is not offered it for a tip it did not send.
  const [tipSentIn, setTipSentIn] = useState(null);
  const tipSent = tipSentIn === renderedGeneration;
  const [tipLinkDismissed, setTipLinkDismissed] = useState(() => readJson(TIP_LINK_PROMPT_KEY, false) === true);
  // The handles of the tip or tip list last sent while the page is open,
  // with the wallet that sent them (`generation`, and `view`, its view
  // token), the tip list's id (`list`, else null), the reason saving them
  // all failed (`error`, the tip list's page) and why saving each one
  // failed (`failed`, by handle, under its Activity row): its outcome
  // offers saving those not among the wallet's X contacts (`tipSavePrompt`
  // on the tip list's page, `tipSaveRows` under their rows in Activity),
  // in that wallet only, and saves nothing without the tap. Cleared once
  // they are saved or the offer is dismissed, so that outcome never offers
  // them again.
  const [tipSaveIn, setTipSaveIn] = useState(null);
  // A tip, or a tip list (`recipients`: `[{ handle, shown?, name? }]`, `list`
  // its id), made by the wallet `view` names, now shown. A list whose offer
  // was answered before (`X_CONTACTS_KEY`, its `list`) offers nothing again.
  const tipMade = (view, recipients, list = null) => {
    setTipSentIn(walletGeneration.current);
    const answered = list && xContactBook(readJson(X_CONTACTS_KEY, null))?.list === list;
    setTipSaveIn(answered ? null : { id: Symbol("tip save"), generation: walletGeneration.current, view, recipients, list, error: "", failed: {} });
  };
  const openTipList = (view) => setTipBatch({ generation: renderedGeneration, view, names: { ...NAMES.as(view), profile: NAMES.profile } });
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
  // Report an issue full screen (report.jsx), over whatever is open:
  // `{ screen }`, where it was opened from, null for the screen under it.
  const [reportOpen, setReportOpen] = useState(() => (pendingReport ? { screen: null } : null));
  const reportsOn = useReportsOn();
  useEffect(() => {
    const open = () => setReportOpen({ screen: null });
    reportLinkListeners.add(open);
    return () => reportLinkListeners.delete(open);
  }, []);
  const [loginError, setLoginError] = useState({ message: "", key: 0 });
  // The tap on the prerendered login (`earlyTap`), which only the first
  // login takes: one shown again (after a wallet failed to open) waits for
  // a tap of its own, and keeps the error it shows.
  const [loginTap, setLoginTap] = useState(earlyTap);
  useEffect(() => {
    if (screen !== "login") setLoginTap(null);
  }, [screen]);
  const [balance, setBalance] = useState(cache.balance ?? null);
  const [transfers, setTransfers] = useState(cache.transfers ?? []);
  // The payments and tips this tab has handed to the wallet and the wallet
  // has not finished, one Activity row each (`sendingRows`), from the moment
  // a send is accepted (`send`) until the wallet's own rows are shown:
  // making a payment (a tip's handle resolved, its escrow asked for, its
  // coin proved and saved) takes seconds, and until then the history has
  // nothing to show for it. A row the wallet's row has replaced is kept,
  // done, with the payment it stands for (`dropSettled`), for that
  // payment's row to keep the sending row's key while it is listed. Each row names the wallet it is made in
  // (`view`): Activity shows it only for that wallet. Kept in this tab
  // alone, like `givingGifts`, and never saved: a reload meanwhile loses
  // it, and the wallet's row shows once the wallet has saved the payment.
  // `sendingMarks` counts the marks of what the wallet has made
  // (`settleSending`), for a history read to tell whether it began after
  // one (`refresh`, `dropSettled`); `sendIds`, the sends, for their rows' ids.
  const [sending, setSending] = useState([]);
  const sendingMarks = useRef(0);
  const sendIds = useRef(0);
  // The view (wallet-view.js) the balance and history on screen were read
  // under: the cached one, which the app shows before the wallet opens,
  // until a history read gives the wallet's own. Every action on what the
  // screen shows takes it.
  const [walletView, setWalletView] = useState(() => keptView(cache.view));
  // The view shown, for work that outlives the render that started it.
  const shownView = useRef(walletView);
  shownView.current = walletView;
  const [price, setPrice] = useState(cache.price ?? 0);
  const [tab, showTab] = useState("home");
  const currentTab = useRef(tab);
  currentTab.current = tab;
  const flowOrigins = useRef({ send: "home", request: "home" });
  const sendClose = useRef(null);
  const requestClose = useRef(null);
  const [sendStart, setSendStart] = useState({ address: "", key: 0 });
  // Each wallet session owns a draft holder. Exiting panes retain the old
  // holder, so their late effects cannot restore the replaced wallet's draft.
  const sendDraft = useRef({ current: null });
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
  // A contact Send's or Activity's contacts card asked: Request opens on the
  // pad for it, for this visit.
  const [requestContact, setRequestContact] = useState(null);
  // The top section above the tab bar: Send puts the balance or the payments there.
  const [sendTop, setSendTop] = useState(null);
  // Request's top section: the amount it asks, which Request puts there.
  const [requestTop, setRequestTop] = useState(null);
  // A slot going (its screen left, WalletFrame) clears only itself, not
  // the one of a Send or Request opened anew in the same render.
  const sendTopSlot = useCallback((el) => {
    setSendTop(el);
    return () => setSendTop((now) => (now === el ? null : now));
  }, []);
  const requestTopSlot = useCallback((el) => {
    setRequestTop(el);
    return () => setRequestTop((now) => (now === el ? null : now));
  }, []);
  // Whether Send's card takes the top section's room too.
  const [sendFull, setSendFull] = useState(false);
  // Send's scanner footer above the tab bar.
  const [sendFoot, setSendFoot] = useState(null);
  const [sendHasFoot, setSendHasFoot] = useState(false);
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
  const [payees, rememberPayees] = usePayees();
  const [entryLabels, giveEntryLabel] = useEntryLabels();
  const [giftNotice, setGiftNotice, takeGift, createGiftWallet, dismissGiftNotice] = useGift(rememberPayees);
  // The wallet's contacts and introductions, the requests contacts sent it,
  // and the addresses of its cards and requests for each contact, as the last
  // refresh read them. They are the wallet's, not this browser's.
  // `view` is the view they were read under, which every contact call
  // takes: a book read under another view than the screen's is not shown.
  const [listedBook, setBook] = useState({ contacts: [], introductions: [], paidIntroduced: [], requested: [], sent: [], received: [], addresses: {}, view: null });
  const book = sameShown(listedBook.view, walletView) ? listedBook : { contacts: [], introductions: [], paidIntroduced: [], requested: [], sent: [], received: [], addresses: {}, view: walletView };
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
  // Whom a transfer paid or came to. A received coin names the contact
  // that told this wallet it paid (`payer`, the wallet's: the handoff was
  // authenticated under that contact's card key; never the holder of a
  // card the payer attached), else it pays one of this
  // wallet's addresses, whose request says which contact it was given to.
  // A sent payment names the contact the wallet recorded it went
  // to when it paid (`payee`; or the contact whose card its mailbox is),
  // never one a later request to its mailbox names, else a name given to
  // the mailbox its handoff went to; never by its address, which anyone can
  // pair with a mailbox of their own.
  const payeeOfTransfer = (tx) => tx.direction === "OUTGOING"
    ? tx.payee ?? (tx.recipientMailbox ? keptAtMailbox(tx.recipientMailbox) : undefined)
    : tx.payer ?? payeeOf(tx.counterparty);
  const nameOfTransfer = (tx) => {
    const who = payeeOfTransfer(tx);
    return who === "faucet" ? "Faucet" : typeof who === "string" && who.startsWith(LABEL_PREFIX) ? who.slice(LABEL_PREFIX.length) : book.contacts.find((c) => c.id === who)?.name;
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
  // A request made for Request's code and then asked of a contact instead.
  const retireRequest = async (request) => {
    const { actions } = await requestContextWhenReady(metadataIdentity, renderedGeneration);
    await actions.retire(request);
  };
  // The contact being removed, by its id, while `removeContact` runs,
  // wherever it was asked (a contact's row or its page). It is kept here,
  // above the tabs, so a Contacts tab left and opened again meanwhile still
  // greys its rows' Remove, and the Edit of the contact going, and the
  // removal is not asked twice. Its ref is the one judged, so a second call
  // made before the screen shows the first is refused too.
  const [contactRemoval, setContactRemoval] = useState(null);
  const contactRemovalNow = useRef(null);
  // Why the last removal failed (`{ id, text }`), kept here too, wherever it
  // was asked, so it is said once by what is shown when it answers or later,
  // whether or not the tab was left meanwhile: the page of the contact it
  // was asked of, while that page is shown, otherwise the Contacts list.
  // Cleared by the next removal, its dismissal (on either), or another
  // wallet shown (`retireShown`).
  const [contactRemovalError, setContactRemovalError] = useState(null);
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
      // A removal that fails may have cancelled some of the requests first,
      // or have been saved all the same: the screen is refreshed either way.
      // One runs at a time (`contactRemoval`), until that refresh is done.
      // A failure, a refusal included, is kept (`contactRemovalError`) for
      // the wallet it was asked of, whoever asked: a contact's page may close
      // as it answers (the refresh dropping a contact removed all the same).
      removeContact: async (id) => {
        const generation = walletGeneration.current;
        const report = (error) => {
          if (generation === walletGeneration.current) setContactRemovalError({ id, text: uiError(error, "Could not remove the contact") });
        };
        if (contactRemovalNow.current !== null) {
          const error = new Error("Another contact is being removed; try again when it is done");
          report(error);
          throw error;
        }
        const removal = { id };
        contactRemovalNow.current = removal;
        setContactRemoval(id);
        setContactRemovalError(null);
        let failure = null;
        try {
          await opened;
          return await contactBook.remove(view, id);
        } catch (error) {
          failure = { error };
          throw error;
        } finally {
          try {
            await refreshRef.current?.();
          } finally {
            if (contactRemovalNow.current === removal) {
              contactRemovalNow.current = null;
              setContactRemoval(null);
            }
            if (failure) report(failure.error);
          }
        }
      },
      // With whether the refresh after it read the wallet open then
      // (`read`): Add and pay opens Send only from a fresh view.
      acceptIntroduction: async (address, name) => {
        await opened;
        const contact = await contactBook.acceptIntroduction(view, address, name);
        const read = (await refreshRef.current?.()) === true;
        return { contact, read };
      },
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
  live.current = { tab, nameOf: (tx) => nameOfTransfer({ ...tx, direction: "INCOMING" }), requestView };
  // A payment that came in while the user was elsewhere than Activity.
  const [notice, setNotice] = useState(null);
  // The list cards on show, each of which takes the notice in as its first row.
  const [noticeCards, setNoticeCards] = useState(0);
  const claimNotice = useCallback(() => {
    setNoticeCards((n) => n + 1);
    return () => setNoticeCards((n) => n - 1);
  }, []);
  useEffect(() => {
    if (!notice) return;
    const timer = setTimeout(() => setNotice(null), NOTICE_MS);
    return () => clearTimeout(timer);
  }, [notice]);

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
    setContactRemovalError(null);
    sendDraft.current = { current: null };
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
    flowOrigins.current = { send: "home", request: "home" };
    showTab(currentTab.current === "home" ? "home" : "activity");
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
  // A refresh asked for while the tab was hidden, made once it is shown.
  const refreshWhenShown = useRef(false);
  useEffect(() => {
    const shown = () => {
      if (document.visibilityState === "hidden" || !refreshWhenShown.current) return;
      refreshWhenShown.current = false;
      refreshRef.current?.();
    };
    document.addEventListener("visibilitychange", shown);
    return () => document.removeEventListener("visibilitychange", shown);
  }, []);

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

  // True once it read the wallet open now and showed it (`shownView` is
  // that wallet's view), false where it showed nothing.
  const refresh = useCallback(async () => {
    // A hidden tab reads the wallet once it is shown again: its calls would
    // wait for that all the same (client-wallet.js), and refreshes asked
    // for meanwhile would pile up behind them.
    if (document.visibilityState === "hidden") {
      refreshWhenShown.current = true;
      return false;
    }
    refreshedAt.current = Date.now();
    // What the wallet had made of this tab's sends when this read began:
    // its history then lists those, and their sending rows go once it is
    // shown (below).
    const reading = sendingMarks.current;
    let read = false;
    try {
      await opened;
      const owner = metadata.identity;
      const generation = walletGeneration.current;
      const { available, view: balanceView } = await wallet.getBalance();
      const { transfers: history, mailboxPayments, requested: asking, contacts: listed, introductions, paidIntroduced = [], failedIncoming, sentRequests: sent = [], receivedRequests: received = [], publicationFailure: publication, view } = await wallet.getHistory(20);
      const known = await contactAddresses(listed, wallet.parseRequest);
      if (!metadata.isCurrent(owner) || generation !== walletGeneration.current) return;
      // A read that straddled another wallet's arrival is not shown: the
      // next one, all of one wallet, is.
      if (!sameView(balanceView, view)) return;
      setPublicationFailure(publication);
      // The wallet lists a contact's request once, newest last; Activity shows the newest first.
      const next = { contacts: listed, introductions, paidIntroduced, failedIncoming, requested: [...asking].reverse(), sent, received, addresses: known, mailboxPayments, view };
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
          : requests.length ? `${requests.length} new payment requests` : fresh.length ? "New contact request" : null;
        if (text && live.current.tab !== "activity") setNotice({ text, key: Date.now(), plain: !requests.length, kind: "pending" });
      }
      seenMail.current = { owner, ids: mail };
      setBook((previous) => JSON.stringify(previous) === JSON.stringify(next) ? previous : next);
      dismissSettled(view, introductions);
      // Another copy of the wallet shown (the same seed and metadata, a new
      // keyfile instance): a switch like any other, which the metadata
      // cannot see.
      const before = shownView.current;
      if (before && !sameView(before, view) && before.identity === view.identity && before.generation === view.generation) retireShown();
      shownView.current = view;
      read = true;
      setWalletView(view);
      setBalance(available);
      setBalanceRead(true);
      // Unchanged history keeps its array, so the rows do not render again.
      setTransfers((prev) => (JSON.stringify(prev) === JSON.stringify(history) ? prev : history));
      // The sending rows of what the wallet made before this read began are
      // done in this same update, which React renders as one with the
      // history: that history lists the payment (the wallet's calls run one
      // at a time, and this read was asked for after the call that made it
      // had returned), and the payment's row is drawn under the sending
      // row's key (`sendingView`), so the one row is updated in place, never
      // two shown and never none. A read begun earlier may predate the
      // payment and leaves the row; one that lists it all the same (asked
      // for while the wallet was making it, and run after) gives its row
      // that key in the render that shows it, and this one keeps it.
      setSending((list) => dropSettled(list, reading, history, (row) => sameShown(row.sending.view, view)));
      writeCache({ balance: available, transfers: history, view });
      pruneTipSentRef.current?.(view, history);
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
        if (activity) showActivity("received");
        if (text) setNotice({ text, key: Date.now(), kind: "received" });
      }
    } catch {
    } finally {
      // A refresh follows every change another tab makes to the wallet, and
      // fails once it is gone: Request is checked again either way.
      if (live.current.tab === "request") verifyShownRef.current?.();
    }
    return read;
  }, []);
  refreshRef.current = refresh;

  // Ask the bridge where unsettled withdrawals stand, and make any claim it
  // does not hold yet. The wallet's own record says which are unsettled, so
  // one whose payment has left Activity's page is still followed.
  const withdrawalsChecked = useRef({ checked: 0, retried: 0 });
  // The withdrawals whose claim the bridge refused for its token with no
  // kept token left to try, by payment id: Activity offers to unlock.
  const [needingToken, setNeedingToken] = useState([]);
  // Those of them whose bridge's gate asks for a sign-in.
  const [needingSignIn, setNeedingSignIn] = useState([]);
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
  // A claimed tip's row shows when it was sent, where this browser kept
  // that for the wallet (`TIP_SENT_KEY`), else when its payout arrived.
  const [savedTipSent, setSavedTipSent] = useState(() => (NAMES ? readJson(TIP_SENT_KEY, {}) : {}));
  useStoredBy(TIP_SENT_KEY, setSavedTipSent, {});
  const tipSentTimesShown = useMemo(() => tipSentTimes(savedTipSent), [savedTipSent]);
  const shownTransfers = useMemo(() => {
    const marked = transfers.map((t) => (t.withdrawal && needingToken.includes(t.id) ? { ...t, withdrawal: { ...t.withdrawal, needsToken: true, ...(needingSignIn.includes(t.id) ? { needsSignIn: true } : {}) } }
      : t.direction === "INCOMING" && t.coin && payees[`coin:${t.coin}`] === "gift" ? { ...t, giftClaimed: true } : t));
    return NAMES ? markReceivedTips(markTips(marked, tipBook.tips), tipAccounts, tipSentTimesShown) : marked;
  }, [transfers, needingToken, needingSignIn, tipBook, tipAccounts, payees, tipSentTimesShown]);
  const contactRequests = useMemo(
    () => contactRequestRows({ sent: book.sent, received: book.received, requested: shownRequested, transfers: shownTransfers, mailboxPayments: book.mailboxPayments, hidden: hiddenRequests }),
    [book.sent, book.received, shownRequested, shownTransfers, book.mailboxPayments, hiddenRequests],
  );
  // The requests introductions carried, open until paid: the wallet says
  // which it has paid (a payment to one's address, landed or not) and which
  // are settled, every payment to them confirmed (`settled`, the check its
  // dismissal makes). One paid is listed as paid (`paidIntroduced`), from
  // its introduction and, once that is dismissed as settled, from the
  // wallet's record of it.
  const introduced = useMemo(
    () => book.introductions.flatMap((introduction) => introduction.requests.filter((request) => !request.paid).map((request) => ({ introduction, request }))),
    [book.introductions],
  );
  const paidIntroduced = useMemo(
    () => paidIntroducedRows({ introductions: book.introductions, records: book.paidIntroduced ?? [] }),
    [book.introductions, book.paidIntroduced],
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
  // The restore's answer this page holds until it is saved
  // (`answerRestore`): `{ handles, shown, saving }`, `shown` the wallet
  // generation it was given in. Not kept across a reload, where a question
  // still saved as open is asked again.
  const heldRestore = useRef(null);
  // The wallet generation whose question was answered here: it is not shown
  // again in this page, whether or not its answer is saved yet.
  const [restoreAnsweredIn, setRestoreAnsweredIn] = useState(null);
  // The profiles of the handles this wallet tipped (`PROFILES_KEY`), as
  // saved: Send's suggestions and Activity's pictures.
  const [savedProfiles, setSavedProfiles] = useState(() => (NAMES ? readJson(PROFILES_KEY, {}) : {}));
  useStoredBy(PROFILES_KEY, setSavedProfiles, {});
  const xProfiles = useMemo(() => tipProfiles(savedProfiles), [savedProfiles]);
  // The X handles this wallet saved as contacts, with the handles it
  // removed (`X_CONTACTS_KEY`), as saved: the starters and none removed
  // while it has saved none, and where what is saved cannot be read, for
  // display. Each with the display name it was saved with, else its tipped
  // profile's, else none.
  const [savedX, setSavedX] = useState(() => (NAMES ? readJson(X_CONTACTS_KEY, null) : null));
  useStoredBy(X_CONTACTS_KEY, setSavedX, null);
  const xBook = useMemo(() => xContactBook(savedX) ?? xContactBook(null), [savedX]);
  const xContactList = useMemo(() => (NAMES
    ? xBook.contacts.map((c) => ({ ...c, name: c.name || savedProfile(xProfiles, c.handle)?.name || "" }))
    : []), [xBook, xProfiles]);
  // Change the saved X contacts of the wallet `view` names
  // (`changeXContacts`, with `list` a tip list whose offer is answered,
  // once every one of `handles` is saved where given), and show them as
  // saved: refused, changing nothing, once that wallet is not the one open.
  const changeSavedX = async (view, change, list, handles) => {
    if (!isView(view)) throw walletChangedError();
    const saved = await changeXContacts(view, change, list, handles);
    setSavedX(readJson(X_CONTACTS_KEY, null));
    return saved;
  };
  const tipped = useMemo(() => (NAMES ? tippedHandles(shownTransfers, xProfiles) : []), [shownTransfers, xProfiles]);
  // Send to's recent payees, from the history shown (`recentPayees`).
  const sendRecents = useMemo(() => recentPayees(shownTransfers, contactOfTransfer), [shownTransfers, book.contacts, payees]);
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
  const freshTipChecks = () => ({ checked: 0, listed: 0, watchUntil: 0, collected: 0, toppedUp: 0, low: null, collectNow: false, arriving: false, tried: {} });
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
  // for none. The question closes at once and the page holds the answer
  // (`heldRestore`) until it is saved, in the wallet's turn, which may wait
  // behind work queued before it, as a restored wallet's first sync. The
  // first answer stands: another given while it is held (a second tap as
  // the question closes) changes nothing.
  const answerRestore = (handles, shown) => {
    if (heldRestore.current?.shown === shown) return;
    heldRestore.current = { handles, shown, saving: false };
    setRestoreAnsweredIn(shown);
    saveRestoreAnswer();
  };
  // The answer this page holds, saved in the wallet it was given for, one
  // save at a time. Dropped, with nothing saved, once another wallet (or
  // another copy of this one) is installed: that wallet's own question
  // shows. A save storage refuses keeps it held, with nothing said, and
  // every tips' check tries again (`checkTips`).
  const saveRestoreAnswer = async () => {
    const held = heldRestore.current;
    if (!held || held.saving) return;
    held.saving = true;
    const drop = () => {
      if (heldRestore.current === held) heldRestore.current = null;
    };
    let session = null;
    try {
      await opened;
      if (held.shown !== walletGeneration.current) return drop();
      session = walletSession();
      if (!session) return;
      await updateRestore(session.view(), session.token, (saved) => restoreAnswered(saved, held.handles));
      drop();
      if (!session.current()) return;
      showRestore();
      // Taken up on the next refresh, not a sync interval later.
      if (held.handles?.length) {
        tipsChecked.current.checked = 0;
        setTimeout(() => refreshRef.current?.(), 0);
      }
    } catch (e) {
      if (!session?.current() || e?.walletChanged) drop();
    } finally {
      held.saving = false;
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
      // So is an answer to it this page holds (`saveRestoreAnswer`).
      if (heldRestore.current) await saveRestoreAnswer();
      const asking = confirmReceived(session);
      if (asking) await asking;
      const checks = tipsChecked.current;
      const due = now - checks.checked >= TIP_CHECK_MS;
      // Soon after a claim, the linked handles' tips are listed (and any
      // that reached the service since claimed) every TIP_WATCH_MS.
      const listing = due || (now < checks.watchUntil && now - checks.listed >= TIP_WATCH_MS);
      const arrivingDue = checks.arriving && now - checks.collected >= PAYOUT_CHECK_MS;
      if (listing || checks.collectNow || arrivingDue) {
        checks.collectNow = false;
        checks.collected = now;
        if (listing) checks.listed = now;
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
          const found = listing && linked ? await claimInBackground(session, entry) : null;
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
  // failure), claims them as the dialog does (`claim_tips`), in the
  // session the sync began for: so a tip that reaches the service after
  // the dialog's claim looked (one sent before the link that the service
  // did not hold yet, or one escrowed while the handle had no unused
  // bundle) comes in without the dialog. One claim at a time per wallet (`oneClaim`): none is made while another, the
  // dialog's or this one's, is in flight, nor while the dialog is open on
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
    const dialogBusy = claimOpenRef.current && !(shown?.step === "claimed" && sameSession(shown.session, session) && shown.handle === handle && shown.id === id);
    if (!due.length || claimTurn.current || dialogBusy || !current()) {
      if (current()) showListedPayouts(session, { handle, id }, waiting);
      return { waiting, payouts: null };
    }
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
  // A background claim's outcome, told as a dialog's claim the user closed
  // is: its rows kept in the claim's state (`claimView`) with the modal
  // left as it is, so the "Your tips arrived" banner and its backup prompt
  // show once a tip is in. Rows shown already move by its answers
  // (`withClaim`); with the dialog closed and its banner dismissed, only
  // those not settled are kept, and the banner is offered again for the
  // tips this claim brings. With the dialog open on this handle's claim,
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
    // As after the dialog's claim: collect at once, so the service is told,
    // and keep watching while the payout is made.
    if (claims.attempts.length) {
      tipsChecked.current.collectNow = true;
      tipsChecked.current.watchUntil = Date.now() + TIP_WATCH_FOR_MS;
      setTimeout(() => refreshRef.current?.(), 0);
    }
  };
  // A listing that claimed nothing still shows the tips this wallet claimed
  // before whose payout the service lists as not yet in (tips.js,
  // `withListedPayouts`): after a reload, say, they show as arriving in
  // Activity and the claim's rows, and move on as any claim's rows do.
  const showListedPayouts = (session, entry, waiting) => {
    setClaimView((prev) => {
      const same = !!prev?.rows && sameSession(prev.session, session) && prev.handle === entry.handle && prev.id === entry.id;
      const next = withListedPayouts(prev, entry, waiting, { same, open: claimOpenRef.current });
      return next === prev || same ? next : { ...next, session };
    });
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
  // closed); kept after the modal closes while its tips arrive, so the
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
  // Each claim row whose payout address and sent time are known has that
  // time saved for the claim's wallet (`TIP_SENT_KEY`, tips.js
  // `withTipSentTimes`) as soon as its rows name them, so the payout's own
  // row shows it from the moment the wallet lists it, after a reload too.
  // Written only when something is new; a failed write leaves the arrival
  // time shown, nothing else.
  useEffect(() => {
    const session = claimView?.session;
    if (!NAMES || !claimView?.rows || !session?.current()) return;
    const rows = claimView.rows;
    const now = Date.now();
    const saved = tipSentTimes(readJson(TIP_SENT_KEY, {}));
    if (withTipSentTimes(saved, rows, now) === saved) return;
    changeTipSentTimes(session.token, (times) => withTipSentTimes(times, rows, now))
      .then(() => { if (session.current()) setSavedTipSent(readJson(TIP_SENT_KEY, {})); }, () => {});
  }, [claimView]);
  // After each Activity read, the sent times no row needs any more are
  // dropped (tips.js `prunedTipSentTimes`): those of payouts no longer
  // among the transfers listed, unless still on their way.
  const pruneTipSent = (view, history) => {
    if (!NAMES) return;
    const shown = claimViewRef.current;
    const keep = shown?.rows && shown.session?.current() ? shown.rows.filter((r) => !rowSettled(r)).map((r) => r.to) : [];
    const now = Date.now();
    const saved = tipSentTimes(readJson(TIP_SENT_KEY, {}));
    if (prunedTipSentTimes(saved, history, { keep, now }) === saved) return;
    changeTipSentTimes(view, (times) => prunedTipSentTimes(times, history, { keep, now }))
      .then(() => setSavedTipSent(readJson(TIP_SENT_KEY, {})), () => {});
  };
  const pruneTipSentRef = useRef(null);
  pruneTipSentRef.current = pruneTipSent;
  const [backupAsked, setBackupAsked] = useState(false);
  const backupAskedRef = useRef(false);
  backupAskedRef.current = backupAsked;
  // The claim of this tab in flight (the dialog's, or the sync's,
  // `claimInBackground`), or null: one at a time. The dialog's waits for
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
      // Tips still on their way, and any reaching the service just after
      // this claim looked, are listed and collected every few seconds.
      tipsChecked.current.watchUntil = Date.now() + TIP_WATCH_FOR_MS;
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
  // The claim of a linked entry (`{ handle, id }`, a chip of Contacts' own
  // card), or, with none, the sign-in that links another handle.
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
  // effect, below). The browser-wide record beside it names only the names
  // service, for a return that lands in another tab: that one asks first.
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
      try { beginSignIn(localStorage, NAMES.origin, Date.now()); } catch {}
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
      const signedGates = new Set();
      const list = await claimWithdrawals({
        list: (token, payment) => wallet.withdrawals.list(view, token, payment),
        // The gate of the bridge `withdrawal` was made for, which its
        // tokens must be of.
        gate: async (withdrawal) => {
          const status = await wallet.withdrawals.status(view, withdrawal.id);
          if (!status.gate) return null;
          if (status.gate.signin) signedGates.add(String(withdrawal.id));
          await settleWithdrawalTokens(view, status.gate);
          return { gate: status.gate, owner: ownerOf(view) };
        },
        tokens: withdrawalTokens,
        lock: tokenLock,
        hold: tokenHold,
      });
      const stuck = list.filter((w) => w.needs_token).map((w) => String(w.id));
      setNeedingToken((prev) => (prev.join() === stuck.join() ? prev : stuck));
      const signing = stuck.filter((id) => signedGates.has(id));
      setNeedingSignIn((prev) => (prev.join() === signing.join() ? prev : signing));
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
        setLoginError((current) => ({ message: uiError(e, "Could not unlock wallet"), key: current.key + 1 }));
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
    // Neither runs in a hidden tab, which is refreshed once shown (`refresh`).
    const poll = setInterval(() => {
      if (document.visibilityState === "hidden") return;
      // Bridge availability can recover independently of wallet history.
      wallet.withdrawRails?.recheck();
      const now = Date.now();
      if (now - refreshedAt.current >= WALLET_FALLBACK_POLL_MS) refresh();
      else if (NAMES && refreshedAt.current && now - tipsChecked.current.checked >= TIP_CHECK_MS && savedTipHandles().links.length) checkTipsRef.current?.();
    }, NAMES ? TIP_CHECK_MS / 2 : WALLET_FALLBACK_POLL_MS);
    // Soon after a claim, and while a payout is arriving, the tips' sync
    // runs on a quicker clock (TIP_WATCH_MS), one run at a time.
    let watching = null;
    const tipWatch = NAMES && setInterval(() => {
      if (document.visibilityState === "hidden" || watching || !refreshedAt.current) return;
      const checks = tipsChecked.current;
      if (Date.now() >= checks.watchUntil && !checks.arriving) return;
      watching = Promise.resolve(checkTipsRef.current?.()).finally(() => { watching = null; });
    }, TIP_WATCH_MS / 2);
    // An open Lightning payment settles in seconds, sooner than the wallet
    // has reason to refresh: it is asked about on its own clock, for the
    // wallet Activity last showed.
    const lightningPoll = setInterval(() => {
      if (document.visibilityState !== "hidden") checkLightningRef.current?.(shownView.current);
    }, LIGHTNING_CHECK_MS);
    return () => {
      cancelled = true;
      unsubscribe();
      clearInterval(poll);
      if (tipWatch) clearInterval(tipWatch);
      clearInterval(lightningPoll);
      clearTimeout(timer);
    };
  }, [screen, refresh]);

  // `amount` and `queued` (its id) when a queued payment is sent again.
  // `choices`: the disclosure switches as a payment being made again had
  // them (`{ tell, attach }`, null where left alone), so Retry, Send again
  // and Queue keep what the user chose.
  // `choices` (`choicesOf`) also carries the intent the payment was last
  // confirmed as (`reviewed`), and whether its request must still be open
  // (`requireUnpaid`, a request paid from its Activity row), and whether
  // it is a withdrawal or Lightning payment tried again (`retried`), whose
  // review opens without the page before it.
  // Whether the Send open works from the withdrawal kept at the post step
  // (opened from it, or kept it): closing it drops it then.
  const sendPrefilled = useRef(false);
  const openSend = useCallback((address = "", amount = 0, queued = null, choices = {}) => {
    if (queued && removedQueued.current.has(queued)) return;
    // Remove only retired queue items: the other scheduled payments and
    // the selected survivor keep their place in Send.
    sendDraft.current.current = filterSendDraft(sendDraft.current.current, (p) => !p.queued || !removedQueued.current.has(p.queued));
    setSendStart((prev) => ({ address, amount, queued, retried: choices.retried === true, tell: choices.tell ?? null, attach: choices.attach ?? null, reviewed: choices.reviewed ?? null, requireUnpaid: choices.requireUnpaid === true, listed: choices.listed ?? null, draft: choices.draft === true, prefilled: choices.prefilled === true, key: prev.key + 1 }));
    sendPrefilled.current = choices.prefilled === true;
    if (currentTab.current !== "send") flowOrigins.current.send = currentTab.current;
    showTab("send");
  }, [showTab]);

  // The claim link, or the X sign-in back: the claim opens over the wallet.
  useEffect(() => {
    if (screen !== "wallet" || !pendingClaim) return;
    const intent = pendingClaim;
    pendingClaim = null;
    setClaimOpen(true);
    if (intent.start) return setClaimView({ step: "start" });
    const { returned, started, begun } = intent;
    if (returned.outcome !== "signed_in") return setClaimView({ step: "failed", outcome: returned.outcome, message: signInMessage(returned.outcome) });
    // The code goes only to the names service that issued it: the one this
    // tab's sign-in was started at, the one a faucet opt-in's link names, or
    // else the one a sign-in begun in another tab of this browser lately was
    // started at (`begun`: a phone's return in a new tab). With the app's
    // names service another by now, or none named, nothing is sent; signing
    // in again issues a code here. `begun` grants nothing a link naming
    // `service` could not, and the code still goes to `NAMES.origin` only.
    const issuer = started ? started.names : (returned.service ?? begun);
    if (!issuer || issuer !== NAMES.origin) {
      const outcome = issuer ? "other_service" : "not_started_here";
      return setClaimView({ step: "failed", outcome, message: signInMessage(outcome) });
    }
    const shown = walletGeneration.current;
    (async () => {
      const session = await claimSessionFor(shown, null);
      if (!session) return;
      // A sign-in this tab did not start (a link from elsewhere: the
      // faucet's opt-in, say, or a return that landed in another tab than
      // the one that began it) is linked only once the user says so, to the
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

  // A withdrawal this wallet left at the post step (Post on X, Copy text):
  // a phone often reloads a tab left for X. Once a read names the wallet,
  // and whenever the page is shown again, Send opens filled in with its
  // destination and amount, to go on as any withdrawal does from there (a
  // waiting withdrawal's Unlock, in Activity), unless Send or Unlock is
  // open already.
  // A sign-in for withdrawals that came back goes first: its unlock step
  // opens in Activity with how it came back, its pass used at once if this
  // tab began it for this wallet, and the withdrawal kept is taken up after.
  const resumeWithdrawal = useRef(() => {});
  resumeWithdrawal.current = () => {
    if (screen !== "wallet" || !balanceRead || !walletView) return;
    if (pendingWithdrawReturn) {
      const signIn = signedInBack(pendingWithdrawReturn, (view) => sameWallet(keptView(view), walletView));
      pendingWithdrawReturn = null;
      forgetWithdrawSignIn({ session: sessionStorage, local: localStorage });
      if (wallet.withdrawals.configured) {
        setActivityShown({ panel: "unlock", wallet: walletView, payment: signIn.payment, prefilled: true, signIn });
        showTab("activity");
        return;
      }
    }
    if (currentTab.current === "send" || (currentTab.current === "activity" && activityView === "unlock")) return;
    const draft = withdrawalDrafts.read(ownerOf(walletView));
    if (!draft) return;
    if (draft.unlock != null) {
      setActivityShown({ panel: "unlock", wallet: walletView, payment: draft.unlock, prefilled: true });
      showTab("activity");
    } else openSend(draft.to, draft.amount, null, { prefilled: true });
  };
  useEffect(() => { resumeWithdrawal.current(); }, [screen, balanceRead, walletView?.identity]);
  useEffect(() => {
    const shown = () => {
      if (document.visibilityState !== "hidden") resumeWithdrawal.current();
    };
    document.addEventListener("visibilitychange", shown);
    return () => document.removeEventListener("visibilitychange", shown);
  }, []);

  useEffect(() => {
    if (screen !== "wallet" || !pendingProtocolPayment) return;
    const payment = normalizeScannedPayment(pendingProtocolPayment);
    pendingProtocolPayment = null;
    if (payment) openSend(payment);
  }, [screen, openSend]);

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

  // `selected`: Activity opens the saved request it shows for this visit.
  const openRequest = (selected = false, contact = null) => {
    setDisplaySelectedRequest(selected);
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
    if (currentTab.current !== "request") flowOrigins.current.request = currentTab.current;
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
    if (!contact) return showActivity("pending");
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
  // The faucet page's own claim is paid to a request made for it alone,
  // which no ask stands for: its address is labelled the Faucet's before
  // the page has it, so the claim's payment reads Received from Faucet, as
  // an ask's does.
  const faucetPageDestination = async (provider) => {
    const destination = await faucetDestination(provider);
    if (provider === "direct") {
      const { address } = await wallet.parseRequest(destination);
      rememberPayees({ [address]: "faucet" });
    }
    return destination;
  };
  const faucetTab = useFaucetTab({
    scope: faucetContext.token, onAsk: askFaucet, onDestination: faucetPageDestination, onReturn: returnToFaucet,
    offers, asks: faucetAsks, welcomed, busy: faucetBusy,
    coordinationAvailable: canCoordinateFaucet, claims: faucetClaims, notice: faucetNotice,
    tipsFull: tipEntries.links.length >= MAX_LINKED_HANDLES,
  });

  // Get coins: the faucet's page in a new tab, and a notice that it is there.
  const openFaucet = () => {
    if (faucetTab.open()) setNotice({ text: "Faucet opened in a new tab", key: Date.now(), plain: true, anywhere: true });
  };

  // The faucet's own request, from its status, and its mailbox: Send tells a
  // payment to the faucet by them (it carries no contact card), and Activity
  // names one Faucet. The faucet is not listed among the contacts.
  const faucetPayRequest = offers.status?.request ?? null;
  const [parsedFaucet, setParsedFaucet] = useState(null);
  const faucetPayMailbox = parsedFaucet?.request === faucetPayRequest ? parsedFaucet.mailbox : null;
  useEffect(() => {
    if (!faucetPayRequest) return;
    let active = true;
    wallet.parseRequest(faucetPayRequest).then(({ mailbox }) => { if (active) setParsedFaucet({ request: faucetPayRequest, mailbox }); }, () => {});
    return () => { active = false; };
  }, [faucetPayRequest]);
  const faucetContact = wallet.FAUCET ? { request: faucetPayRequest, mailbox: faucetPayMailbox } : null;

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
    // The payments it makes: a batch, one payment, or none where it is a
    // tip list alone (`tips`, which follows any payments).
    const scheduled = payment.batch ?? (payment.tips && !payment.address ? [] : [payment]);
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
        openSend("", 0, null, { draft: true });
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
    const view = scheduled[0]?.reviewed?.view ?? payment.withdraw?.view ?? payment.lightning?.view ?? payment.tip?.view ?? payment.tips?.view ?? null;
    if (!view) return { accepted: false, reason: "The wallet is still opening" };
    // Accepted: Activity shows the send at once, one row a payment and one
    // a tip (`sendingRows`), named as Send named each payee, until the
    // wallet's own rows take their place. A withdrawal and a Lightning
    // payment show none: their rows come from the bridge and the payout
    // service, and say where those stand.
    const id = ++sendIds.current;
    const rows = payment.withdraw || payment.lightning ? [] : sendingRows({
      send: id, view, before: transfers.map((t) => t.id),
      payments: payment.tip ? [] : scheduled.map((p) => {
        const address = p.recipient?.address || p.address;
        return {
          amount: p.amount, address: p.recipient?.address ?? null, queued: p.queued ?? null, contact: p.recipient?.payee?.contact != null,
          to: p.recipient?.payee?.name || (p.recipient?.mailbox && nameAtMailbox(p.recipient.mailbox)) || (address?.length > 21 ? shortAddress(address) : address),
        };
      }),
      tips: payment.tip ? [payment.tip] : payment.tips ? payment.tips.recipients : [],
    });
    if (rows.length) setSending((list) => [...rows, ...list]);
    // The wallet has made this send's payments ("payment") or tips ("tip"):
    // their rows show until a history read begun after now is shown
    // (`refresh`), which lists what was made, and in its update become the
    // payments' own rows, under the same keys (`dropSettled`). The
    // mark is counted here, before the refresh that follows is asked for,
    // never in the state update, which React runs later.
    const settle = (kind) => {
      const at = ++sendingMarks.current;
      setSending((list) => settleSending(list, id, kind, at));
    };
    const context = { holder, saved, current, removed, beforePay, rejectRemoved, report, view, settle };
    const operation = payment.withdraw ? sendWithdrawal(payment.withdraw, report)
      : payment.lightning ? sendLightning(payment.lightning, report)
      : payment.tip ? sendTip(payment.tip, context)
      : payment.tips ? sendWithTips(scheduled, !!payment.batch, payment.tips, context)
      : sendPayments(scheduled, !!payment.batch, context);
    // An unexpected error cannot establish that no payment was made.
    operation.catch((e) => report({ key: Date.now(), title: "Could not send payment", detail: uiError(e, "Could not send payment") }, "unknown"));
    // However the send ends, the rows of what the wallet did not make go at
    // once: refused, interrupted, its route changed, another wallet shown,
    // its outcome unknown or an unexpected error. The failure banner says
    // what happened, and a queued payment's row is shown again.
    if (rows.length) {
      const over = () => setSending((list) => dropUnsettled(list, id));
      operation.then(over, over);
    }
    return { accepted: true };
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
            action: () => { if (current()) { setFailure(null); openSend("", 0, null, { draft: true }); } },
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
  // True once the wallet made the payment (whatever followed it), so a tip
  // list sent with it (`sendWithTips`) goes only after a payment made now.
  const sendPayments = async (scheduled, batch, context) => {
    const { holder, saved, current, removed, beforePay, rejectRemoved, report, view, settle } = context;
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
      if (!current()) return true;
      complete();
      // Marked made before the refresh is asked for: its read shows the
      // payments, and their sending rows become their rows.
      settle("payment");
      refresh().then(() => current() && wallet.deliverPending());
      return true;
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
            openSend("", 0, null, { draft: true });
          },
        }, "not-made", { removedQueued: done.map((p) => p.queued).filter(Boolean), sentPayments: done.map((p) => p.id) });
      }
      const outcome = attempted ? e?.paymentOutcome ?? "unknown" : "not-made";
      if (outcome === "made") {
        complete();
        settle("payment");
        report(e?.publisherCode === "PersistenceRequired" ? null : { key: Date.now(), landing: true, resending: true, title }, "made");
        refresh();
        return true;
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
              return openSend("", 0, null, { draft: true });
            }
            const payment = latestDraftPayment(items[0], holder);
            openSend(payment.address, payment.amount, payment.queued, { ...choicesOf(payment), reviewed: null });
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
            openSend(payment.address, payment.amount, payment.queued, choicesOf(payment));
          }),
        }, outcome, queue && landing ? { queue } : {});
      }
    }
    if (current()) refresh();
  };

  // A send from the review of a list with X handles on it (`tips`: `{
  // recipients, view }`, each recipient its route as confirmed and its own
  // amount), after its payments (`scheduled`, none for handles alone).
  // First the wallet's room is checked again as it is now and the tip list
  // saved in this browser, so nothing is paid where it cannot be kept (a
  // list saved earlier and not sent included). Then the payments, made as
  // any batch or payment is (`sendPayments`, which reports their failure):
  // unless the wallet made them, the saved list is cleared and no tip goes.
  // Then the tip list, through the saved list (`sendTipBatch`), cleared
  // once the wallet has made the tips. Tips that fail stay saved, to resume
  // from the tip list (Open tip list), and the failure says plainly what
  // went out and what did not.
  const sendWithTips = async (scheduled, batch, { recipients }, context) => {
    const { current, report, view, settle } = context;
    const names = NAMES.as(view);
    const paying = scheduled.length > 0;
    const openList = { actionLabel: "Open tip list", action: () => { if (!current()) return; setFailure(null); openTipList(view); } };
    const draft = { id: Array.from(crypto.getRandomValues(new Uint8Array(16)), (byte) => byte.toString(16).padStart(2, "0")).join(""), recipients };
    try {
      await opened;
      if (!current()) return;
      const limits = await names.batchLimits();
      const total = tipBatchTotal(recipients) + scheduled.reduce((sum, p) => sum + p.amount, 0);
      const refusal = total > limits.balance ? "Your balance is too low for this send."
        : recipients.filter(({ route }) => route === "escrow").length > limits.escrows ? `This wallet has room for ${limits.escrows} more claimable tips.`
        : "";
      if (refusal) return report({ key: Date.now(), title: "Nothing was sent", detail: refusal }, "not-made");
      await names.saveTipBatch(draft);
    } catch (e) {
      if (!current() || e?.walletChanged) return;
      const saved = /already saved/.test(e?.message ?? "");
      return report({
        key: Date.now(), title: "Nothing was sent",
        detail: saved ? "A tip list saved earlier has not been sent. Send or clear it first." : namesErrorMessage(e),
        ...(saved ? openList : {}),
      }, "not-made");
    }
    if (paying && !(await sendPayments(scheduled, batch, context))) {
      await names.clearTipBatch(draft.id, false).catch(() => {});
      return;
    }
    if (!current()) return;
    const before = paying ? "The payment to your contacts went out, but the tips did not. " : "";
    // From here the list is saved: a review still open is not given it
    // back to slide again, and the failure says where it waits.
    const failed = (detail) => report({ key: Date.now(), title: "Tips not sent", detail: `${before}${detail}`, ...openList }, paying ? "made" : "not-made", {}, false);
    try {
      await names.sendTipBatch(draft);
      settle("tip");
      if (current()) tipMade(view, recipients, draft.id);
      tipsChecked.current.checked = 0;
      await names.clearTipBatch(draft.id, true).catch(() => {});
      refresh().then(() => current() && wallet.deliverPending());
      return;
    } catch (e) {
      if (!current() || e?.walletChanged) return;
      if (e?.namesCode === "route_changed" || e?.namesCode === "key_changed") {
        failed(`@${e.tipHandle}'s tip route changed. Open the tip list to review it and send the tips.`);
      } else if (e?.paymentOutcome === "made" || e?.paymentOutcome === "unknown") {
        // Made, as the wallet's own record of the list says: done.
        const made = await names.loadTipBatch().then((saved) => saved.draft?.id === draft.id && saved.ids.length > 0, () => false);
        if (made) {
          if (current()) tipMade(view, recipients, draft.id);
          tipsChecked.current.checked = 0;
          await names.clearTipBatch(draft.id, true).catch(() => {});
          settle("tip");
          refresh();
          return;
        }
        report({ key: Date.now(), title: "Tip outcome unavailable", detail: "The wallet may have created these tips. Open the tip list to see them.", ...openList }, "unknown", {}, false);
      } else {
        failed(`${namesErrorMessage(e, e?.tipHandle)} Open the tip list to send them.`);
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
  const sendTip = async ({ handle, amount, registered, address, account, profile }, { current, beforePay, report, view, settle }) => {
    const made = () => profile && keepTipProfile(view, profile);
    // The handle as X writes it where its profile says, and its name.
    const tipped = [{ handle, shown: profile?.handle?.toLowerCase() === handle ? profile.handle : handle, name: profile?.name ?? "" }];
    let attempted = false;
    try {
      await opened;
      if (!current()) return;
      attempted = true;
      await NAMES.as(view).tip(handle, amount, registered && !address && account
        ? { beforePay, route: "account", address: null, account }
        : { beforePay, route: registered ? "registered" : "escrow", address: registered ? address : null });
      made();
      if (!current()) return;
      tipMade(view, tipped);
      tipsChecked.current.checked = 0;
      settle("tip");
      refresh().then(() => current() && wallet.deliverPending());
      return;
    } catch (e) {
      if (!current() || e?.walletChanged) return;
      const outcome = attempted ? e?.paymentOutcome ?? "unknown" : "not-made";
      const title = `Tipping @${handle} ${formatBtc(amount)}`;
      if (outcome === "made") {
        made();
        tipMade(view, tipped);
        settle("tip");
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
  // the bridge is made from Activity's background check. Before it is
  // handed to the wallet, any new withdrawal the wallet left at the post
  // step (`withdrawalDrafts`) is dropped, so a reload while the wallet works on
  // it offers nothing; it is kept again only where this attempt is known
  // to have made nothing (a "not-made" failure, or another wallet
  // installed first), for the user to try again after a reload, if it was
  // this withdrawal's own and nothing has been kept since.
  const sendWithdrawal = async ({ to, amount, gate, owner, view, reuse }, told) => {
    // A waiting withdrawal's Unlock kept there is another withdrawal's:
    // left alone.
    const kept = withdrawalDrafts.read(owner);
    if (kept && kept.unlock == null) withdrawalDrafts.clear(owner);
    // Only this withdrawal's own record, and only into a slot nobody has
    // written since: never over another flow's prefill.
    const keepAgain = () => {
      if (kept?.to === to && kept.amount === amount && !withdrawalDrafts.read(owner)) withdrawalDrafts.save(owner, { to, amount });
    };
    const report = (notice, outcome, extra) => {
      if (outcome === "not-made") keepAgain();
      told(notice, outcome, extra);
    };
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
      if (e?.walletChanged) return keepAgain();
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
        detail: landing ? "" : e?.noTokens ? `${usedUpMessage(gate, lightningOnly(withdrawalTokens, owner, gate))}. Nothing was sent.` : e?.scriptReused ? `${ADDRESS_USED_WARNING} Nothing was sent.` : uiError(e, "Could not withdraw"),
        actionLabel: "Retry",
        action: () => {
          setFailure(null);
          openSend(to, amount, null, { retried: true });
        },
      }, "not-made", e?.scriptReused ? { scriptReused: true } : {});
    }
  };

  // Pay Lightning through the Lightning payout service: an ordinary payment to the
  // service's quote, which pays the Lightning address or invoice within
  // seconds or pays the coins back. Once the payment is made, Activity
  // follows it (`checkLightning`).
  // Where the service takes a withdrawal token (`gate`), one is taken for it
  // from the kept ones as a Bitcoin withdrawal's is, and the withdrawal kept
  // at the unlock step is dropped, and kept again, as `sendWithdrawal` does.
  const sendLightning = async ({ to, amount, view, metadata, feeCap, budget, gate = null, owner }, told) => {
    const total = budget ?? amount;
    const kept = gate && withdrawalDrafts.read(owner);
    if (kept && kept.unlock == null) withdrawalDrafts.clear(owner);
    const keepAgain = () => {
      if (kept?.to === to && kept.amount === total && !withdrawalDrafts.read(owner)) withdrawalDrafts.save(owner, { to, amount: total });
    };
    const report = (notice, outcome) => {
      if (outcome === "not-made") keepAgain();
      told(notice, outcome);
    };
    try {
      await opened;
      const pay = (token) => wallet.lightning.pay(view, to, amount, metadata, feeCap, budget, ...(token ? [token] : []));
      const payment = await (gate ? withdrawWithTokens({
        withdraw: pay,
        used: (token) => wallet.withdrawals.used(view, token),
        tokens: withdrawalTokens,
        owner,
        gate,
        lock: tokenLock,
        hold: tokenHold,
        verify: true,
        lightning: true,
      }) : pay());
      if (payment.recovered) {
        report({ key: Date.now(), title: "Earlier payment found", detail: "Activity shows the earlier payment for this amount. You can start a separate payment from Send." }, "unknown");
      }
      lightningChecked.current = 0;
      refresh().then(() => wallet.deliverPending());
    } catch (e) {
      // Another wallet was installed before this one's turn came: nothing
      // was spent, and the wallet on screen now did not ask for this.
      if (e?.walletChanged) return keepAgain();
      // An earlier attempt of these terms whose outcome was never heard,
      // asked under address details that changed since: nothing was made
      // now, and a separate payment is started only on the payer's word.
      if (e?.earlierIntent) {
        report({ key: Date.now(), title: "Check the earlier Lightning payment", detail: e.message,
          actionLabel: "Start a separate payment", action: async () => {
            try {
              await wallet.lightning.forgetAttempt(view, e.earlierIntent);
              setFailure(null);
              openSend(to, amount, null, { retried: true });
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
      const outcome = e?.noTokens ? "not-made" : e?.paymentOutcome ?? "unknown";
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
        title: landing ? "Last payment still landing" : e?.noTokens ? "No withdrawals left" : `Paying ${formatBtc(amount)} over Lightning failed`,
        detail: landing ? "" : e?.noTokens ? `${usedUpMessage(gate)}. Nothing was sent.` : uiError(e, "Could not pay over Lightning"),
        actionLabel: "Retry",
        action: () => {
          setFailure(null);
          openSend(to, amount, null, { retried: true });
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
  // The same read says which of their payments the wallet still holds
  // unsent (`unsent`, by address): those read as being sent, with no Take
  // back, wherever their payment is in the history, listed or not.
  const [giftFundingShown, setGiftFunding] = useState({ view: null, of: {}, unsent: [] });
  const giftFunding = sameShown(giftFundingShown.view, walletView) ? giftFundingShown.of : {};
  const unsentGifts = useMemo(() => new Set(sameShown(giftFundingShown.view, walletView) ? giftFundingShown.unsent : []), [giftFundingShown, walletView]);
  const giftsNow = useRef(gifts);
  giftsNow.current = gifts;
  const readGiftFunding = (view) => {
    const addresses = giftsNow.current.filter((g) => g.status !== "claimed" && typeof g.address === "string").map((g) => g.address);
    if (!addresses.length) return;
    const answered = (of, unsent) => setGiftFunding((now) => (sameView(now.view, view) && JSON.stringify([now.of, now.unsent]) === JSON.stringify([of, unsent]) ? now : { view, of, unsent }));
    wallet.giftsFunded(view, addresses).then(
      ({ paid, unsent }) => answered(Object.fromEntries(addresses.map((address) => [address, paid.includes(address)])), unsent),
      () => { if (sameView(shownView.current, view)) answered(Object.fromEntries(addresses.map((address) => [address, null])), []); },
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
  const takeBackGift = async (entry, view) => {
    if (!sameView(view, shownView.current) || takingBack.current.has(entry.id)) return;
    const gift = readGifts().find((g) => g.id === entry.id && g.address === entry.address);
    if (!gift || gift.status === "claimed" || wallet.givenHere(gift) !== true || (gift.owner && gift.owner !== view.identity)) return;
    takingBack.current.add(gift.id);
    setTakingBackGifts(new Set(takingBack.current));
    try {
      // Whether its payment has gone out, read now from the wallet's whole
      // history in the view taking it back: not from Activity's page, which
      // may not list it, nor from a refresh that may not have landed yet.
      // A payment still unsent cannot reach the courier, and a claim would
      // only wait on it; one that cannot be read starts no claim either.
      let unsent;
      try {
        ({ unsent } = await wallet.giftsFunded(view, [gift.address]));
      } catch {
        setGiftNotice({ title: "Could not take back the gift", description: "Its payment could not be checked, so nothing was taken back. Try again in a moment." });
        return;
      }
      if (unsent.includes(gift.address)) {
        setGiftNotice({ title: "Could not take back the gift", description: "Its payment has not gone out yet. It can be taken back once it has." });
        return;
      }
      // Kept beside its record until the claim settles, as its pending
      // claim is, so that the claim resumed after a reload still reads as
      // a take-back for this wallet (`givenBy`). A browser that refuses the
      // write still takes it back; only that wording after a reload is lost.
      try {
        givenGiftStore.markTakingBack(gift.id, view);
      } catch {}
      if (await takeGift(gift.secret, view, true)) {
        try {
          givenGiftStore.advance(gift.id, "claimed");
        } catch {
          // The wallet has settled the claim. A subsequent status read can
          // still update the row when local storage becomes writable again.
        }
        syncGifts();
      }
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
    const early = TABS.find((t) => t.label === globalThis.__earlyTab || (t.value === "activity" && globalThis.__earlyTab === "View activity"));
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
    setLoginError((current) => (current.message ? { ...current, message: "" } : current));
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

  // What Activity's card shows, kept for the view it was opened under: the
  // backup words and a contact's page are that wallet's, so another wallet
  // installed starts at its history.
  const [activityShown, setActivityShown] = useState(() => ({ panel: "history", wallet: walletView }));
  const activityView = sameShown(activityShown.wallet, walletView) ? activityShown.panel : "history";
  // `payment`: for the "unlock" panel, the waiting withdrawal it unlocks,
  // whose bridge's gate the post's tokens are claimed under.
  const setActivityView = (panel, payment = null) => setActivityShown({ panel, wallet: walletView, payment });
  // Activity's filter (`ActivityFilter`), kept while the page is open, so it
  // survives a change of tab; a reload starts at All. Under Sent and
  // Received, the type chips chosen (`activityRowTypes`), none for every type,
  // and none again whenever the segment changes.
  const [activityFilter, setActivityFilterShown] = useState("all");
  const [activityTypes, setActivityTypes] = useState([]);
  // A value of an earlier build's, Requests, reads as Pending, which
  // replaced it (`activityFilterValue`).
  const setActivityFilter = (value) => {
    setActivityFilterShown(activityFilterValue(value));
    setActivityTypes([]);
  };
  // Activity's search: null while closed, else what is typed in it, kept
  // as the filter is.
  const [activitySearch, setActivitySearch] = useState(null);
  // Activity opened to show an entry the segment `kind` lists ("sent",
  // "received" or "pending"; null where it may be any): a filter that hides
  // it gives way to All, and neither a type chip nor a search hides it.
  const showActivity = (kind = null) => {
    setActivityFilterShown((now) => (kind !== null && now === activityFilterValue(kind) ? now : "all"));
    setActivityTypes([]);
    setActivitySearch(null);
    showTab("activity");
  };
  // The backup words, in Activity's card, as Hold for backup shows them:
  // what a claim's tips ask for once they are in.
  const showBackup = () => {
    setBackupAsked(true);
    setActivityView("backup");
    showTab("activity");
  };
  useEffect(() => {
    if (tab !== "activity") setActivityView("history");
  }, [tab]);
  const changeCourier = async () => {
    const shown = request;
    if (!shown) return;
    const renamed = await wallet.nameCourier(shown);
    setRequest((now) => (now === shown ? renamed : now));
  };
  const acceptCards = useAcceptCards();
  // The X handles linked to this wallet, on Contacts' own card.
  const youHandles = NAMES ? { links: tipEntries.links, onOpen: openClaim, full: tipEntries.links.length >= MAX_LINKED_HANDLES } : null;
  const people = usePeople(walletView);
  const activityBackup = activityView === "backup";
  const courierChanged = async () => { await changeCourier(); showRequest(null); };

  const selectTab = (next) => {
    if (next === "request") openRequest();
    else if (next === "send") openSend();
    else {
      setActivityView("history");
      people.setPanel({ view: "list" });
      showTab(next);
    }
  };

  // A contact card's link: Contacts, its card in Add contact, once the
  // wallet is read (the form belongs to the wallet open when it was set).
  useEffect(() => {
    if (screen !== "wallet" || !balanceRead || !pendingProtocolContact) return;
    const card = pendingProtocolContact;
    pendingProtocolContact = null;
    showTab("contacts");
    people.setPanel({ view: "add", card });
  }, [screen, balanceRead]);

  const nestedContact = people.panel.view !== "list";
  const closeContact = () => {
    const back = people.panel.back;
    people.setPanel({ view: "list" });
    if (tab === "activity") setActivityView("history");
    else if (back) showTab(back);
  };
  const close = tab === "send" || tab === "request"
    ? { label: tab === "send" ? "Close Send" : "Close Request", onClick: () => {
      // Closing a Send that works from the withdrawal kept at the post step
      // drops it; another Send's leaves it alone.
      if (tab === "send") {
        if (sendPrefilled.current && walletView) withdrawalDrafts.clear(ownerOf(walletView));
        sendPrefilled.current = false;
      }
      const back = tab === "send" ? sendClose.current : requestClose.current;
      if (back) {
        back();
        return;
      }
      const origin = flowOrigins.current[tab];
      flowOrigins.current[tab] = "home";
      showTab(origin);
    } }
    : tab === "activity" && activityBackup
      ? { label: "Close the backup words", onClick: () => setActivityView("history") }
      : (tab === "contacts" && nestedContact) || (tab === "activity" && activityView === "contacts")
        ? { label: "Close contact details", onClick: closeContact } : null;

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
        onDismiss={() => dismissGiftNotice(giftNotice)}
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
  const showBanner = tab === "home" || (tab === "activity" && activityView === "history");
  const visibleBannerKey = showBanner ? banner?.key : null;
  useLayoutEffect(() => {
    if (bannerBody.current) bannerBody.current.scrollTop = 0;
  }, [visibleBannerKey]);
  const bannerTurn = turns.length > 1 && {
    at: turns.indexOf(banner) + 1,
    of: turns.length,
    next: () => setBannerPick({ key: String(turns[(turns.indexOf(banner) + 1) % turns.length].key), raises: bannerRaises.current }),
  };

  // Wait for Send's footer so the notice does not cover its confirmation.
  const shownNotice = notice && (tab === "send" ? sendHasFoot : tab === "request" || notice.anywhere) ? notice : null;
  const noticeMessage = shownNotice && { key: shownNotice.key, text: shownNotice.text, onOpen: shownNotice.plain ? undefined : () => { setNotice(null); setActivityView("history"); showActivity(shownNotice.kind); }, onDismiss: () => setNotice(null) };
  // The banner takes space in the frame above the card; one opened tall
  // scrolls there so the Activity rows and footer still have room.
  const cardOpen = !!cardOwner && sameShown(cardOwner.view, walletView);
  // The browser's back steps back as the frame's × does (screen-history.js):
  // a screen with that × is a step back in the history, and so is each
  // dialog over the wallet that closes. So is a tab other than Home: back
  // from one with nothing open on it opens Home, whichever tabs were shown
  // before it, and back from Home leaves the wallet.
  // Activity's filter is one more while it is not All: back sets All.
  const onTab = tab === "activity" || tab === "contacts" || tab === "settings";
  const filtered = tab === "activity" && activityFilter !== "all";
  useBackSteps(screen === "wallet" && onTab);
  useBackSteps(screen === "wallet" && filtered);
  useBackSteps(screen === "wallet" && !!close);
  useBackSteps(screen === "wallet" && cardOpen);
  useBackSteps(screen === "wallet" && !!activeTipBatch);
  useBackSteps(screen === "wallet" && NAMES && claimOpen && !!shownClaim);

  // Unlocked after a sign-in for a new withdrawal: Send opens filled in with
  // the one kept as the user left for it, on its review, to be slid for. No
  // approval was kept, so nothing goes out by itself.
  const continueWithdrawal = () => {
    const draft = walletView && withdrawalDrafts.read(ownerOf(walletView));
    setActivityView("history");
    if (draft?.to) openSend(draft.to, draft.amount, null, { prefilled: true, retried: true });
    else openSend();
  };

  const renderSend = (inActivity) => (
    <SendFlow
      inActivity={inActivity}
      closeRef={inActivity ? undefined : sendClose}
      start={inActivity ? { unlock: { payment: activityShown.payment }, prefilled: activityShown.prefilled === true, signIn: activityShown.signIn ?? null } : sendStart}
      draft={inActivity ? null : sendDraft.current}
      header={sendTop}
      onFull={inActivity ? undefined : setSendFull}
      foot={!inActivity && sendHasFoot ? sendFoot : null}
      onFoot={inActivity ? undefined : setSendHasFoot}
      book={book}
      nameAtMailbox={nameAtMailbox}
      actions={contactActions}
      faucet={faucetContact}
      balance={balance}
      price={price}
      onSend={send}
      onGift={sendGift}
      gifts={gifts}
      onTakeBackGift={(entry, view) => {
        setActivityView("history");
        showActivity("sent");
        takeBackGift(entry, view);
      }}
      // A link to a gift this wallet made takes it back, as when it is
      // opened (`givenBy`).
      onGiftLink={(secret, view) => takeGift(secret, view, null)}
      onDone={() => { setActivityView("history"); showActivity("sent"); }}
      onUnlocked={inActivity && activityShown.payment == null ? continueWithdrawal : claimAfterUnlock}
      onPrefilled={inActivity ? undefined : () => { sendPrefilled.current = true; }}
      tipped={tipped}
      profiles={xProfiles}
      xContacts={xContactList}
      xRemoved={xBook.removed}
      recents={sendRecents}
      onTipList={NAMES?.batchAvailable && walletView ? () => openTipList(walletView) : null}
    />
  );

  // Give the banner and pager a shared height limit so history has room.
  const renderBanner = () => (
    <div className="flex max-h-[min(200px,32dvh)] shrink-0 flex-col">
      <div ref={bannerBody} className="no-scrollbar min-h-0 overflow-y-auto [overflow-anchor:none]">
        <AnimatePresence initial={false}>
          {banner && (
            <Collapse key={banner.key}>
              <div className={bannerTurn ? "pb-1" : "pb-3"}>{banner}</div>
            </Collapse>
          )}
        </AnimatePresence>
      </div>
      {banner && bannerTurn && (
        <div className="flex shrink-0 items-center justify-end gap-1 pb-2 text-[12px]">
          <span aria-live="polite">{bannerTurn.at} of {bannerTurn.of}</span>
          <TextAction icon={CHEVRON_RIGHT_ICON} label="Show the next notice" onClick={bannerTurn.next}>Next</TextAction>
        </div>
      )}
    </div>
  );
  // The claim's tips on their way, for the wallet shown (`arrivingTipRows`).
  // One row a tip: a payout the wallet already lists (handed over, not in
  // the balance yet) is that row, marked as the tip (`markArrivingTips`).
  const arrivingClaim = shownClaim?.session?.current() ? shownClaim : null;
  const arrivingTips = arrivingClaim ? arrivingTipRows(arrivingClaim, shownTransfers) : [];
  const activityTransfers = useMemo(() => (arrivingClaim ? markArrivingTips(shownTransfers, arrivingClaim) : shownTransfers), [shownTransfers, arrivingClaim]);
  // The sends this tab is making in the wallet shown (`sending`), each
  // shown until the history lists what it made, whose row then takes the
  // sending row's key (`sendingView`, `rowKey`) for as long as this tab
  // shows it, so it is the same row throughout; another wallet's are
  // neither shown nor key anything here. A queued payment being sent shows
  // as its sending row alone while that row is not done, shown or given
  // way: the queue keeps it until the wallet has made it
  // (`completeQueued`), and it comes back if the wallet did not.
  const walletSending = sending.filter((row) => sameShown(row.sending.view, walletView));
  const { shown: shownSending, keys: sendingKeys, pending: pendingSending } = sendingView(walletSending, activityTransfers);
  const keyedTransfers = sendingKeys.size ? activityTransfers.map((t) => (sendingKeys.has(String(t.id)) ? { ...t, rowKey: sendingKeys.get(String(t.id)) } : t)) : activityTransfers;
  const sendingQueued = new Set(pendingSending.map((row) => row.sending.queued).filter(Boolean));
  const listedQueued = sendingQueued.size ? shownQueued.filter((q) => !sendingQueued.has(q.id)) : shownQueued;
  const haveHistory = Boolean(shownSending.length || arrivingTips.length || transfers.length || shownQueued.length || gifts.length || requests.length || contactRequests.rows.length || introduced.length || paidIntroduced.length || book.failedIncoming?.length);
  // Activity's rows, for its list, Home's preview and the chips offered.
  const activityRows = historyRows({
    sending: shownSending, transfers: keyedTransfers, queued: listedQueued, gifts, giftFunding, givingGifts, unsentGifts, takingBackGifts,
    walletIdentity: walletView?.identity ?? null, walletInstance: walletView?.instance ?? null,
    requests, requestStatus, contactRows: contactRequests.rows, introduced, paidIntroduced, failedIncoming: book.failedIncoming, arrivingTips, contacts: book.contacts, paidRequests: contactRequests.paid,
  });
  // What Pending's rule reads besides the rows (`pendingGroup`): the
  // wallet's word on its requests, and what this browser can do with a
  // faucet ask, as the ask's row reads it.
  const pendingContext = { requestStatus, faucet: { busy: faucetBusy, welcomeAvailable: offers.welcome, coordinationAvailable: canCoordinateFaucet } };
  // With no X handle linked, where the network offers X tips: the sign-in
  // that links one, which Received offers while it shows nothing.
  const linkX = NAMES && !tipEntries.links.length ? () => openClaim(null) : null;
  // Activity's filter and list, shown with no history too while Received's
  // X tips offers the link; Home's preview and the search wait for rows.
  const showHistory = haveHistory || !!linkX;
  // The type chips Sent or Received offers, and those chosen. A type that
  // stops being offered (its last row gone from the segment) is taken off
  // the choice at once, so the choice and its tags never disagree, and a
  // later row of that type brings no filter back.
  const chipOptions = activityChips(activityRows, activityFilter, contactOfTransfer, [], pendingContext);
  const shownTypes = activityTypes.filter((type) => chipOptions.some((c) => c.value === type));
  useEffect(() => {
    if (shownTypes.length < activityTypes.length) setActivityTypes(shownTypes);
  });
  // After a tip is sent, with no X handle linked: one line offering the
  // sign-in that links one, in Activity and on a tip list's outcome, until
  // it is dismissed, which lasts in this browser (`TIP_LINK_PROMPT_KEY`).
  const tipLinkPrompt = linkX && tipSent && !tipLinkDismissed ? {
    key: "tip-link", text: "Link your X account to receive tips",
    action: { label: "Link", onClick: linkX },
    onDismiss: () => {
      setTipLinkDismissed(true);
      writeJson(TIP_LINK_PROMPT_KEY, true);
    },
  } : null;
  // After a tip or a tip list sent, to handles not among the wallet's X
  // contacts: on the tip list's page a quiet line that saves them, one
  // ("Save @handle to contacts") or all of them ("Save to contacts"); in
  // Activity one under the row of each handle's tip (`tipSaveRows`), that
  // saves that handle. Each saves in the wallet that sent them
  // (`changeSavedX`, refused in any other). Gone once they are saved,
  // dismissed, or another wallet is shown; a tip list's answer is kept with
  // its id, so the list reopened does not offer it again. A save that
  // fails turns the line into its reason, with Retry.
  const tipUnsaved = NAMES && tipSaveIn?.generation === renderedGeneration
    ? tipSaveIn.recipients
      .filter((r, i, all) => all.findIndex((o) => o.handle === r.handle) === i && !xContactList.some((c) => c.handle === r.handle))
      .map((r) => ({ handle: r.handle, shown: r.shown ?? savedProfile(xProfiles, r.handle)?.handle ?? r.handle, name: r.name || savedProfile(xProfiles, r.handle)?.name || "" }))
    : [];
  // Saves one handle of the offer, from under its Activity row. A tip
  // list's answer is kept with its id once every recipient's handle is
  // saved, decided in the save's own transaction on the list it writes
  // (`changeXContacts`), so of two saves made at once the later answers
  // it; the offer is answered then, and the line goes with its handle.
  const saveTipHandle = (handle) => {
    const offer = tipSaveIn;
    const entry = tipUnsaved.find((r) => r.handle === handle);
    if (!offer || !entry) return;
    const handles = offer.recipients.map((r) => r.handle);
    const answer = (next) => setTipSaveIn((current) => (current?.id === offer.id ? next(current) : current));
    const failed = (current, reason) => {
      const { [handle]: _, ...rest } = current.failed ?? {};
      return reason ? { ...rest, [handle]: reason } : rest;
    };
    answer((current) => ({ ...current, failed: failed(current, "") }));
    changeSavedX(offer.view, (list) => withXContacts(list, [entry]), offer.list ?? undefined, handles).then(
      (saved) => answer((current) => (allXSaved(saved, handles) ? null : { ...current, failed: failed(current, "") })),
      (e) => answer((current) => ({ ...current, failed: failed(current, uiError(e, "Try again.")) })),
    );
  };
  const saveTipped = () => {
    const offer = tipSaveIn;
    const unsaved = tipUnsaved;
    const answer = (next) => setTipSaveIn((current) => (current?.id === offer.id ? next(current) : current));
    answer((current) => ({ ...current, error: "" }));
    changeSavedX(offer.view, (list) => withXContacts(list, unsaved), offer.list ?? undefined).then(
      () => answer(() => null),
      (e) => answer((current) => ({ ...current, error: uiError(e, "Try again.") })),
    );
  };
  const dismissTipSave = () => {
    const offer = tipSaveIn;
    setTipSaveIn(null);
    // Best effort: a list whose answer is not kept offers it again reopened.
    if (offer?.list) changeSavedX(offer.view, (list) => list, offer.list).catch(() => {});
  };
  const tipSavePrompt = !tipUnsaved.length ? null : tipSaveIn.error ? {
    key: "tip-save-error", error: true,
    text: `Could not save to contacts. ${tipSaveIn.error}`,
    action: { label: "Retry", onClick: saveTipped },
    onDismiss: dismissTipSave,
    dismissLabel: "Dismiss save to contacts",
  } : {
    key: "tip-save",
    quiet: { icon: PERSON_ADD_ICON, label: tipUnsaved.length === 1 ? `Save @${tipUnsaved[0].shown} to contacts` : "Save to contacts", onClick: saveTipped },
    onDismiss: dismissTipSave,
    dismissLabel: "Dismiss save to contacts",
  };
  // Activity's lines under the tips of that outcome: for each handle not
  // saved, under the newest row that tipped it.
  const tipSaveRows = new Map();
  for (const r of tipUnsaved) {
    const row = activityRows.find((tx) => tx.direction === "OUTGOING" && !tx.sending && String(tx.tip?.handle ?? "").toLowerCase() === r.handle.toLowerCase());
    if (row && !tipSaveRows.has(row.id)) tipSaveRows.set(row.id, (
      <TipSaveLine shown={r.shown} error={tipSaveIn.failed?.[r.handle] ?? ""} onSave={() => saveTipHandle(r.handle)} onDismiss={dismissTipSave} />
    ));
  }
  // What waits on this wallet, counted on Activity's tab: Pending's first
  // group, from the same rows and the same rule (`pendingGroup`).
  const waitingCount = waitingOnYou(activityRows, pendingContext);
  // A search open in another wallet waits, hidden, while this one has no
  // rows to search: it narrows nothing, so X tips keeps its link.
  const renderHistory = (compact = false) => (
    <History
      compact={compact}
      below={compact ? null : (tx) => tipSaveRows.get(tx.id) ?? null}
      filter={activityFilter}
      types={shownTypes}
      query={haveHistory ? activitySearch ?? "" : ""}
      onLinkX={linkX}
      history={activityRows}
      pendingContext={pendingContext}
      transfers={shownTransfers}
      onUnlockWithdrawals={(tx) => setActivityView("unlock", tx.id)}
      requestStatus={requestStatus}
      contacts={book.contacts}
      price={price}
      nameOf={nameOfTransfer}
      entryLabels={entryLabels}
      onEntryLabel={giveEntryLabel}
      contactOf={contactOfTransfer}
      payAgainOf={payAgainOf}
      contactCards={new Set(book.contacts.map((c) => c.card))}
      // The wallet cancels no request sent to a contact still pending.
      pendingContacts={new Set(book.contacts.filter((c) => c.pending).map((c) => c.id))}
      acceptCards={acceptCards.on}
      // Add contact with the payer's card in place: within Activity from
      // its list, on the Contacts tab from Home's recent list. Saved, the
      // contact is shown on Contacts (`onAdded`); × returns to where it was
      // opened from (`closeContact`, `back`).
      onAddContact={(card) => {
        if (tab === "activity") setActivityView("contacts");
        else {
          setActivityView("history");
          showTab("contacts");
        }
        people.setPanel({ view: "add", card, fromPayment: true, back: tab === "activity" ? null : tab });
      }}
      // A request paid from its row must still be open when the wallet pays it.
      // Where it was listed goes with it (`listed`): that listing must still hold it.
      onPay={(request, { requireUnpaid = false, listed = null } = {}) => openSend(request, 0, null, { requireUnpaid, listed })}
      // Added and paid: in Send, anonymously, as the wallet pays a
      // contact whose acceptance it has not heard confirmed
      // (`attribution` names nobody until then, and an accepted
      // contact gets no card), so nothing claims to tell them.
      // Send opens in the wallet the book that listed it was read under
      // (`view`), and only while that wallet is still the one shown: a
      // wallet put in place while the acceptance was saved (another copy
      // of the same words included) is not paid from it. The generation is
      // checked too, as the view shown lags a switch until a refresh reads
      // the new wallet (one that fails leaves it the old one), and the
      // refresh after the acceptance must have read the wallet (`read`):
      // another copy of the same words, put in place as it was saved, is
      // seen only by a read, which retires the copy before. Nor does
      // Send open once the user closed the form that asked for it
      // (`wanted`: Cancel, the row closed, another segment), though the
      // contact is still added.
      onAcceptIntroduction={async (introduction, request, name, pay, wanted) => {
        const { view } = book;
        const generation = walletGeneration.current;
        const { contact, read } = await contactActions.acceptIntroduction(introduction.mailbox, name);
        if (!pay || !wanted() || !read || generation !== walletGeneration.current || !sameShown(shownView.current, view)) return;
        // Accepted, the request is the contact's (its record, by the
        // contact's id and its hash): that record must still be open
        // when the wallet pays it, so a cancellation since is not paid.
        const listed = Number.isSafeInteger(contact) ? { received: { contact, hash: request.hash } } : null;
        openSend(request.request, 0, null, { requireUnpaid: true, listed });
      }}
      onDismissIntroduction={(introduction) => contactActions.dismissIntroduction(introduction.mailbox, introduction.requests.map((r) => r.hash)).catch(() => refreshRef.current?.())}
      onResend={(q) => openSend(q.address, q.amount, q.id, choicesOf(q))}
      onTakeBackGift={(gift) => takeBackGift(gift, walletView)}
      onShowRequest={(entry) => {
        showRequest(entry.request);
        openRequest(true);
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
  );
  // `showXContacts`: list the wallet's saved X contacts after its contacts
  // (the Contacts tab), each to tip or remove. Add contact takes an X
  // handle wherever it opens, on networks with X tips.
  const renderContacts = ({ showListAdd = true, showXContacts = false, heading = null, top = null } = {}) => (
    <ContactRows
      top={top}
      heading={heading}
      showListAdd={showListAdd}
      contacts={book.contacts}
      introductions={book.introductions}
      sent={book.sent}
      empty={book.contacts.length === 0}
      allContacts={book.contacts}
      panel={people.panel}
      onPanel={people.setPanel}
      nameField={people.nameField}
      actions={contactActions}
      removal={contactRemoval}
      removalError={contactRemovalError}
      onDismissRemovalError={() => setContactRemovalError(null)}
      // A contact added from a payment's card lands on the Contacts tab's
      // list, where it is now; one added elsewhere, on the list it was added from.
      onAdded={(panel) => (panel.fromPayment ? selectTab("contacts") : people.setPanel({ view: "list" }))}
      onSend={(c) => openSend(c.card)}
      onRequest={(c) => openRequest(false, c)}
      handles={NAMES && showXContacts ? xContactList : undefined}
      onTip={NAMES && showXContacts ? (handle) => openSend(`@${handle}`) : undefined}
      onRemoveHandle={NAMES && showXContacts ? (handle) => changeSavedX(walletView, (list) => withoutXContact(list, handle)) : undefined}
      savedHandles={xContactList.map((c) => c.handle)}
      onAddHandle={NAMES ? (contact) => changeSavedX(walletView, (list) => withXContacts(list, [contact])) : undefined}
    />
  );

  // End the outgoing screen's fade before showing the next screen.
  return (
    <WalletViewContext.Provider value={walletView}>
    <div className="relative">
      {screen !== "wallet" && <WalletBusyNotice className="mx-auto max-w-[400px] px-6 pt-3" />}
      <AnimatePresence initial={false} mode="wait">
        {screen === "gift" ? (
          <Fade key="gift">
            <GiftLanding
              secret={giftLink.secret}
              onCreate={() => {
                // The gift stays kept until its claim has saved it.
                createGiftWallet().then((fresh) => fresh && askFaucet({ first: true }), () => {});
                setScreen("wallet");
              }}
            />
          </Fade>
        ) : screen === "login" ? (
          <Fade key="login">
            <Login
              mainnet={wallet.withdrawals?.l1 === "mainnet"}
              error={loginError.message}
              errorKey={loginError.key}
              restoring={loginTap === "I already have a wallet"}
              createNow={loginTap === "Create new wallet" && GATED}
              onCreate={create}
              onSolve={solve}
              onReport={reportsOn ? (from) => setReportOpen({ screen: from }) : undefined}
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
          </Fade>
        ) : (
          <Fade key="wallet">
            <NoticeContext.Provider value={{ message: noticeMessage, claim: claimNotice }}>
            <MyCardOpen.Provider value={cardOpen}>
            <WalletFrame
              key={walletFrameKey}
              tab={tab}
              viewKey={tab === "send" ? `send-${sendStart.key}` : tab}
              onSelect={selectTab}
              badges={{ activity: waitingCount }}
              title={tab === "send" ? "Send" : tab === "request" ? "Request" : people.panel.view === "add" && (tab === "contacts" || (tab === "activity" && activityView === "contacts")) ? "Add contact" : undefined}
              close={close}
              notice={<WalletBusyNotice className="mb-1" />}
              home={onTab ? () => (filtered ? setActivityFilter("all") : selectTab("home")) : undefined}
              full={tab === "send" ? sendFull : tab !== "request"}
              foot={
                tab === "send" && sendHasFoot ? (
                  <div ref={(el) => el && setSendFoot(el)} className="contents" />
                ) : null
              }
              top={(tab === "send" || tab === "request") &&
                <div ref={tab === "send" ? sendTopSlot : requestTopSlot} className="absolute inset-0" />
              }
            >
              <div className="relative flex min-h-0 flex-1 flex-col overflow-hidden">
                <AnimatePresence initial={false}>
                  {/* A view with no list card has the notice float over its foot. */}
                  {shownNotice && !noticeCards && (
                    <ReceivedNotice key={shownNotice.key} text={shownNotice.text} onOpen={noticeMessage.onOpen} onDismiss={noticeMessage.onDismiss} />
                  )}
                </AnimatePresence>
                <div className="relative flex min-h-0 flex-1 flex-col overflow-x-hidden overflow-y-auto">
                  {tab === "home" && (
                    <WalletHome balance={balance} balanceRead={balanceRead} usd={formatUsd(balance, price)}
                      onSend={() => openSend()} onReceive={() => openRequest()} onActivity={() => selectTab("activity")}
                      onGetCoins={wallet.FAUCET ? openFaucet : undefined}
                      activity={haveHistory ? renderHistory(true) : null} banner={renderBanner()}>
                      <CardNotice />
                    </WalletHome>
                  )}
                  {tab === "contacts" && (
                    <BoxFrame flat view="contacts">
                      {/* Add contact is the header's icon action, as Activity's Search is;
                          it opens on Scan, the usual way a card arrives in person. */}
                      {!nestedContact && <header className="flex shrink-0 items-center justify-between pb-4">
                        <h1 className="text-xl font-bold">Contacts</h1>
                        <PressDepth depth={0} aria-label="Add contact" onClick={() => people.setPanel({ view: "add", scan: true })} className="h-7! w-7! border-0! px-0!">
                          <Icon path={PERSON_ADD_ICON} className="size-[20px]" />
                        </PressDepth>
                      </header>}
                      {renderContacts({ showListAdd: false, showXContacts: true, heading: "Your contacts", top: <YouSection onShare={() => setCardOwner({ view: walletView })} handles={youHandles} /> })}
                    </BoxFrame>
                  )}
                  {tab === "settings" && (
                    <BoxFrame flat view="settings">
                      <h1 className="shrink-0 pb-4 text-xl font-bold">Settings</h1>
                      <WalletSettings actions={contactActions} acceptCards={acceptCards} onCourierChanged={courierChanged} />
                    </BoxFrame>
                  )}
                  {tab === "activity" && (
                    <div className="relative flex min-h-0 flex-1 flex-col overflow-x-hidden">
                    {activityView === "history" && (
                      <ActivityHeader search={haveHistory ? activitySearch : null} onSearch={haveHistory ? setActivitySearch : null} />
                    )}
                    {activityView === "history" && renderBanner()}
                    <BoxFrame flat view={activityView}>
                    {activityView === "unlock" ? renderSend(true) : activityView === "contacts" ? (
                      renderContacts()
                    ) : activityBackup ? (
                      <ActivityLayout history={<BackupWords />} />
                    ) : (
                    <ActivityLayout
                      filter={showHistory && <ActivityFilter value={activityFilter} onChange={setActivityFilter} waiting={waitingCount} chips={chipOptions} chosen={shownTypes} onChips={setActivityTypes} />}
                      message={<><CardMessage message={tipLinkPrompt} /><CardNotice /></>}
                      history={
                        <AnimatePresence initial={false} mode="wait">
                          <motion.div key={showHistory ? "history" : "empty"} {...FADE}>
                            {showHistory ? (
                              renderHistory()
                            ) : (
                              <NoTransactions />
                            )}
                          </motion.div>
                        </AnimatePresence>
                      }
                    />
                    )}
                    </BoxFrame>
                    </div>
                  )}
                  {tab === "request" && (
                    <RequestPanel
                      request={requestCheck ? request : ""}
                      checked={requestCheck}
                      balance={balance}
                      shown={(displaySelectedRequest && requestCheck?.owner && requestCheck.owner === metadataIdentity && requests.find((entry) => entry.request === shownRequest && requestCheck.holds(entry.request))) || null}
                      book={book}
                      price={price}
                      contact={requestContact}
                      header={requestTop}
                      onCreate={createRequest}
                      onRetire={retireRequest}
                      onReveal={revealHeld}
                      onShow={showRequest}
                      actions={contactActions}
                      onAsk={askContact}
                      viewRef={requestView}
                      closeRef={requestClose}
                    />
                  )}
                  {tab === "send" && renderSend(false)}
                </div>
              </div>
            </WalletFrame>
            <AnimatePresence>{cardOpen && <MyCardDialog key="my-card" actions={contactActions} onClose={() => setCardOwner(null)} />}</AnimatePresence>
            {activeTipBatch && (
              <Modal open onClose={() => setTipBatch(null)} title="Tip a list on X">
                <TipBatch names={activeTipBatch.names}
                  linkPrompt={<>
                    {tipLinkPrompt && <CardMessage message={{ ...tipLinkPrompt, action: { label: "Link", onClick: () => { setTipBatch(null); linkX(); } } }} />}
                    <CardMessage message={tipSavePrompt} />
                  </>}
                  onPaid={(recipients, list) => {
                    if (renderedGeneration !== walletGeneration.current) return;
                    tipMade(activeTipBatch.view, recipients, list);
                    tipsChecked.current.checked = 0;
                    refresh().then(() => renderedGeneration === walletGeneration.current && wallet.deliverPending());
                  }}
                  onMade={(recipients, list) => {
                    if (renderedGeneration === walletGeneration.current) tipMade(activeTipBatch.view, recipients, list);
                  }}
                  onActivity={() => { setTipBatch(null); showActivity("sent"); }} />
              </Modal>
            )}
            {NAMES && (
              <Modal open={claimOpen && !!shownClaim} onClose={() => setClaimOpen(false)} title="Claim tips">
                {shownClaim && (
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
                      setClaimOpen(false);
                      showBackup();
                    }}
                  />
                )}
              </Modal>
            )}
            {NAMES && (
              <Modal open={restoreOpen(restoreAsk) && restoreAnsweredIn !== renderedGeneration} onClose={() => {}} showClose={false} closeOnEscape={false} closeOnBackdrop={false} title="X handle">
                <RestoreHandle key={renderedGeneration} unsaved={restoreHeld} onAnswer={(handle) => answerRestore(handle, renderedGeneration)} />
              </Modal>
            )}
            </MyCardOpen.Provider>
            </NoticeContext.Provider>
          </Fade>
        )}
      </AnimatePresence>
      {REPORT && reportOpen && (
        <ReportScreen screen={reportOpen.screen ?? (screen === "wallet" ? tab : screen)} onClose={() => setReportOpen(null)} />
      )}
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
