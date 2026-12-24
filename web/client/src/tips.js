// Tipping X handles (web/README.md, Tips): what Send, Activity and the claim
// read and say, kept apart from the screens so it can be tested on its own.
// The wallet (client-wallet.js, `names`) does the tipping, registering and
// claiming through the network's names service; main.jsx draws it.

import { offersSignInClaims, running } from "./get-coins.js";
import { RESTARTING, restarted } from "./maintenance.js";

// An X handle: 1 to 15 letters, digits or _. The service reads it lowercase.
const HANDLE = /^[A-Za-z0-9_]{1,15}$/;

// The one reading of a handle, whichever way it came (typed, pasted,
// scanned, a tip link, the sign-in's return, the restore's question): the
// text trimmed, one leading `@` taken off, and what is left checked whole as
// a handle, then lowercased; null for anything else. Nothing is cut short or
// mended to fit: a handle too long, or with anything else in it, is
// refused, since reading it as a shorter one would pay someone else.
// (`glass_wallet::names::normalise_handle` reads it the same way.)
export function normaliseHandle(value) {
  const text = String(value ?? "").trim();
  const handle = text.startsWith("@") ? text.slice(1) : text;
  return HANDLE.test(handle) ? handle.toLowerCase() : null;
}

// The handle in what was typed, pasted or scanned on Send, written `@handle`,
// lowercased; null for anything else. A bare word is not taken as a handle:
// only the `@` says it is one.
export function handleFromInput(value) {
  const text = String(value ?? "").trim();
  return text.startsWith("@") ? normaliseHandle(text) : null;
}

// The handle a tip link (`/#tip=@handle`, from any site serving the app)
// names, lowercased; null for anything else.
export function tipFromLink(value, base) {
  const written = tipLinkHandle(value, base);
  return written === null ? null : written.toLowerCase();
}

// The handle a tip link names as the link writes it, without its `@`, to
// show (`tipFromLink` reads it for lookups); null for anything else.
export function tipLinkHandle(value, base) {
  try {
    const url = new URL(String(value ?? "").trim(), base);
    const tip = new URLSearchParams(url.hash.slice(1)).get("tip");
    if (tip === null || normaliseHandle(tip) === null) return null;
    return tip.trim().replace(/^@/, "");
  } catch {
    return null;
  }
}

// The first segment of an X profile link's path that names a page of X's
// own, not an account.
const X_PAGES = new Set(["home", "i", "search", "explore", "settings", "messages", "notifications", "intent", "share", "hashtag", "compose", "login", "signup", "tos", "privacy"]);

// The handle an X profile link (`x.com/<handle>` or `twitter.com/<handle>`,
// with or without `https://`, `www.` or `mobile.`) names, as the link
// writes it; null for anything else, a link to a post or to one of X's
// own pages included.
export function xLinkHandle(value) {
  const text = String(value ?? "").trim();
  if (!/^(https?:\/\/)?((www|mobile)\.)?(x|twitter)\.com\//i.test(text)) return null;
  try {
    const url = new URL(/^https?:\/\//i.test(text) ? text : `https://${text}`);
    const path = url.pathname.split("/").filter(Boolean);
    if (path.length !== 1 || X_PAGES.has(path[0].toLowerCase())) return null;
    return normaliseHandle(path[0]) ? path[0] : null;
  } catch {
    return null;
  }
}

// The X handle Add contact's field holds (web/README.md, Adding a contact):
// `@handle`, an X profile link (`xLinkHandle`) or a tip link
// (`tipLinkHandle`), as `{ handle, shown }` (`handle` lowercased, `shown`
// as written); null for anything else, a contact card among them.
export function contactHandle(value, base) {
  const text = String(value ?? "").trim();
  const shown = text.startsWith("@") ? (normaliseHandle(text) ? text.slice(1) : null) : tipLinkHandle(text, base) ?? xLinkHandle(text);
  return shown ? { handle: shown.toLowerCase(), shown } : null;
}

// The link that opens Send with a tip to `handle` filled in.
export function tipUrl(page, handle) {
  return `${page}#tip=@${handle}`;
}

// Whether a fragment is the claim link, `/#claim`.
export function isClaimLink(hash) {
  return new URLSearchParams(String(hash ?? "").replace(/^#/, "")).has("claim");
}

// An X account's numeric id, as the names service names one: 1 to 32
// ASCII digits. A wallet's name key for the account derives from it.
const ACCOUNT_ID = /^[0-9]{1,32}$/;
export function isAccountId(value) {
  return typeof value === "string" && ACCOUNT_ID.test(value);
}

// The origin of the names service at `url` (`URL.origin`: scheme, host and
// port, as the wallet's `names::service_origin` serialises them too), or
// null for anything that is not an http(s) URL. A one-time sign-in code is
// sent only to the service of the origin it was issued by, compared as
// these strings.
export function namesOrigin(url) {
  try {
    const parsed = new URL(String(url));
    return parsed.protocol === "https:" || parsed.protocol === "http:" ? parsed.origin : null;
  } catch {
    return null;
  }
}

// How the names service's X sign-in came back, from the fragment it returns
// to the app with: `{ outcome, code, handle, id, service }`, `outcome`
// `signed_in` (with the one-time `code`, the account's `handle` and its
// numeric `id`, which the wallet derives the account's name key from, and,
// in a link the faucet's opt-in made, `service`, the origin of the names
// service whose sign-in issued the code; null otherwise), `denied`,
// `expired` or `failed`; null when the fragment is not one. Anything that
// does not read as a sign-in is `failed`.
export const SIGN_IN_OUTCOMES = ["signed_in", "denied", "expired", "failed"];
export function signInReturn(hash) {
  const params = new URLSearchParams(String(hash ?? "").replace(/^#/, ""));
  const outcome = params.get("names");
  if (outcome === null) return null;
  const none = { code: null, handle: null, id: null, service: null };
  if (outcome === "signed_in") {
    const code = params.get("code");
    const handle = normaliseHandle(params.get("handle") ?? "");
    const id = params.get("id");
    if (!code || !/^[A-Za-z0-9_-]{8,64}$/.test(code) || !handle || !isAccountId(id)) return { outcome: "failed", ...none };
    const service = params.has("service") ? namesOrigin(params.get("service")) : null;
    return { outcome, code, handle, id, service };
  }
  return { outcome: SIGN_IN_OUTCOMES.includes(outcome) ? outcome : "failed", ...none };
}

// The fragment a names sign-in returns with, for a sign-in `{ code, handle,
// id }`: what a link to the wallet app carries so the wallet can link the
// account with its own signature (the faucet's opt-in, faucet-direct.jsx),
// with `service`, the origin of the names service the code is for, when
// given: the wallet sends the code nowhere else.
export function signInFragment({ code, handle, id, service = null }) {
  return new URLSearchParams({ names: "signed_in", code, handle, id, ...(service ? { service } : {}) }).toString();
}

// Browser-wide (`localStorage`), beside the tab's own mark of an X sign-in
// (main.jsx, `SIGN_IN_KEY`): `{ names, at }`, the origin of the names service
// a sign-in from this site was begun at and when (`Date.now()`), nothing
// secret and no wallet. A phone often brings the sign-in back in another tab
// than the one that began it (X's app opens the return in a new one), where
// the tab's mark is missing; this record lets such a return send its one-time
// code to the names service this browser began the sign-in at, for
// `SIGN_IN_BEGUN_MS`. It grants nothing a link could not (anyone can link to
// the app with `service=` naming its names service): such a return is still
// not this tab's sign-in, so it is linked only once the user says so.
export const SIGN_IN_BEGUN_KEY = "glass_names_sign_in_begun";
export const SIGN_IN_BEGUN_MS = 30 * 60 * 1000;
// How far ahead of the clock a record's time may be (another tab's clock
// read a moment later, a small correction): further, and it is not read.
const SIGN_IN_BEGUN_AHEAD_MS = 60 * 1000;

// Record, in `storage`, a sign-in begun now at the names service `names`.
export function beginSignIn(storage, names, now) {
  try { storage.setItem(SIGN_IN_BEGUN_KEY, JSON.stringify({ names, at: now })); } catch {}
}

// The names origin of a sign-in begun in this browser within
// `SIGN_IN_BEGUN_MS` of `now`, read from `storage` on a load that is a
// sign-in's return (`returning`), or null. The record is used once: a return
// removes it, and one that is malformed or out of its window is removed on
// any load; a fresh one is left on a load that is not a return, so that the
// wallet opened in another tab while the user is at X does not drop it.
export function takeSignInBegun(storage, now, returning) {
  let names = null, found = false;
  try {
    const raw = storage.getItem(SIGN_IN_BEGUN_KEY);
    found = raw !== null && raw !== undefined;
    const record = found ? JSON.parse(raw) : null;
    const at = record?.at;
    if (typeof record?.names === "string" && record.names && typeof at === "number" && Number.isFinite(at) && at <= now + SIGN_IN_BEGUN_AHEAD_MS && now - at <= SIGN_IN_BEGUN_MS) names = record.names;
  } catch {}
  if (found && (returning || names === null)) {
    try { storage.removeItem(SIGN_IN_BEGUN_KEY); } catch {}
  }
  return returning ? names : null;
}

// The fragment keys the tips' links and the sign-in's return use, which the
// app takes out of the address bar once it has read them.
export const FRAGMENT_KEYS = ["tip", "claim", "names", "code", "handle", "id", "service"];

// What a sign-in that did not finish says; the claim offers it again.
export function signInMessage(outcome) {
  switch (outcome) {
    case "denied": return "X did not sign you in. Try again to claim your tips.";
    case "expired": return "That sign-in expired or was used already. Sign in again.";
    // Begun for a wallet that is not the one open now (another was
    // installed meanwhile): nothing was linked.
    case "other_wallet": return "That X sign-in was started from another wallet, so nothing was linked to this one. Sign in again to link your handle here.";
    // Neither this tab nor, within `SIGN_IN_BEGUN_MS`, any tab of this
    // browser at this address began it, and its link names no tip service
    // (a sign-in begun at another address of the wallet site, or longer ago,
    // returns like this): the code was sent nowhere.
    case "not_started_here": return "That X sign-in wasn't started from this wallet site in this browser, so nothing was sent or linked. Sign in again to link your handle here.";
    // Its one-time code was issued by another tip service than the one
    // this app uses now (the app's tip service changed meanwhile): the code
    // was sent nowhere.
    case "other_service": return "That X sign-in was made with another tip service than this app uses now, so nothing was sent or linked. Sign in again to link your handle.";
    default: return "The X sign-in did not go through. Try again in a moment.";
  }
}

// A names-service failure (its `namesCode`, client-wallet.js), in the words
// the app shows; `handle` is the one it was about.
export function namesErrorMessage(error, handle = "") {
  const who = handle ? `@${handle}` : "This handle";
  // Refused before anything was asked: begun for a wallet not installed now.
  if (error?.walletChanged) return WALLET_CHANGED;
  // The site answered for the tip service while it restarts
  // (maintenance.js), whatever code the module gave that answer.
  if (restarted(error)) return RESTARTING;
  switch (error?.namesCode) {
    case "unreachable": return "The tip service cannot be reached. Try again in a moment.";
    case "handle": return "Not an X handle: 1 to 15 letters, digits or _";
    case "exhausted": return `${who} has no unique address available for your tip. Nothing was sent. Try again later.`;
    case "key_changed": return `${who}'s wallet changed since you last tipped them. Check with them before paying the new one.`;
    case "bad_bundle": return `The tip service's answer for ${who} does not check out. Nothing was sent.`;
    case "not_registered": return `${who} has not linked a wallet.`;
    case "key": return `${who} is linked to another wallet now.`;
    case "account": return "That sign-in did not match its X account. Sign in again.";
    case "code": return "That sign-in expired or was used already. Sign in again.";
    case "expired": return "That tip expired: its sender's wallet takes it back.";
    case "taken_back": return "Its sender took that tip back.";
    case "claimed": return "That tip was claimed already.";
    case "full": return `The tip service holds too many tips for ${who}. Try again later.`;
    case "no_tip": return `No tip of yours is waiting for ${who}.`;
    case "route_changed": return `${who}'s tip route changed. Nothing was sent. Check where it goes now, then tip again.`;
    case "landing": return `Your tip to ${who} has not landed yet. Nothing was taken back: try again once it has.`;
    case "escrows_full": return "This wallet holds too many tips waiting in escrow. Take some back, or wait for them to be claimed or expire.";
    case "other_service": return OTHER_SERVICE_TIP;
    // The tip service serves another network than this wallet's (it was
    // started over since this page loaded): it refused the call, so
    // nothing was sent, linked or claimed.
    case "network": return NETWORK_CHANGED;
    case "malformed": case "refused": case "signature":
      return "The tip service refused. Try again in a moment.";
    default: return String(error?.message || error || "The tip service failed");
  }
}

// What a names call says when the tip service is on another network than
// the wallet open here (`namesCode` `network`): a page loaded before the
// network was started over. A reload loads the current network's app.
export const NETWORK_CHANGED = "This wallet is on another network than the tip service: the network was started over. Nothing was sent, linked or claimed. Reload the app to use the current network.";

// What a step begun for one wallet says once another is installed (the
// names calls' `walletChanged` refusal: wallet-view.js, client-wallet.js).
export const WALLET_CHANGED = "The wallet changed since this began, so nothing was done. Check the wallet shown and try again.";

// The faucet's opt-in (faucet-direct.jsx, faucet-page.jsx): after a claim
// whose X sign-in a wallet launched, the faucet's return carries a names
// sign-in for the account (`#names=signed_in&…`, `faucetNamesReturn`), and
// the faucet page offers to hand it to the wallet app by a link
// (`walletLinkUrl`), where the wallet asks again before it links anything
// with its own signature.
export function faucetTipOffer(handle) {
  return `Also receive tips sent to @${handle} here?`;
}
export function faucetNamesReturn(hash) {
  const returned = signInReturn(hash);
  return returned?.outcome === "signed_in" ? returned : null;
}
// The faucet page's offer for `signIn` (`faucetNamesReturn`): only when the
// return names the origin of the names service that issued its code
// (`service`, the faucet's own, as its callback labels it) and that is the
// names service the page is configured with (`configured`, its URL), which
// the link to the wallet carries; else null, and the code goes nowhere.
// The label is compared, never sent anything.
export function faucetOffer(signIn, configured) {
  const origin = typeof configured === "string" ? namesOrigin(configured) : null;
  return signIn && origin && signIn.service === origin ? signIn : null;
}
export function walletLinkUrl(walletApp, signIn) {
  const url = new URL("/", walletApp);
  url.hash = signInFragment(signIn);
  return url.href;
}

// A date in the app's words: "2 Dec".
export function shortDate(seconds) {
  const date = new Date(Number(seconds) * 1000);
  if (Number.isNaN(date.getTime())) return "";
  return date.toLocaleDateString("en-GB", { day: "numeric", month: "short" });
}

// A sent tip, as Activity shows it: its label, the line under it and, while
// it is in escrow, when it comes back. `tip` is `{ handle, status?,
// expires_at? }`: an escrowed tip (`GlassWallet.tips`) has a status, a
// direct one none. An escrowed tip is `landing` until the tip service holds
// it (it is final and handed over), and only then waits for a claim.
export function tipLabel(tip) {
  return `Tip to @${tip.handle}`;
}
export function tipState(tip) {
  switch (tip.status) {
    // Escrowed with another tip service than this app uses now: its escrow
    // is handed to that one alone, so it waits here until taken back.
    case "landing": return tip.other_service ? OTHER_SERVICE_TIP : "On its way to the tip service";
    case "waiting": return `Waiting for @${tip.handle} to claim`;
    // Its escrow's key spent by a sweep this wallet did not sign: the
    // handle's claim, or another copy of this wallet taking it back.
    case "spent": return "Claimed or taken back";
    case "taken_back": return "Taken back";
    case "refunded": return "Refunded (expired)";
    default: return "";
  }
}
export const OTHER_SERVICE_TIP = "Not sent: this tip was made with another tip service than this app uses now. You can take it back.";
export function tipExpiry(tip) {
  return (tip.status === "waiting" || tip.status === "landing") && tip.expires_at ? `Back to you on ${shortDate(tip.expires_at)} unless claimed` : "";
}

// Whether a sent tip can be taken back from Activity: one still in escrow.
export function tipRevocable(tip) {
  return tip?.status === "waiting" || tip?.status === "landing";
}

// Activity's transfers with each sent tip marked (`tip`): an escrowed tip
// with its escrow's state, by its payment id (`tips`, `GlassWallet.tips`);
// any other by the handle its payment recorded when paid (`tipHandle`,
// activity.js), which forgetting the handle's kept bundle leaves as it is.
export function markTips(transfers, tips) {
  const byPayment = new Map(tips.map((t) => [String(t.payment), t]));
  let changed = false;
  const marked = transfers.map((tx) => {
    if (tx.direction !== "OUTGOING") return tx;
    const escrowed = byPayment.get(String(tx.id));
    const tip = escrowed ? { handle: escrowed.handle, status: escrowed.status, expires_at: escrowed.expires_at ?? null, escrow: escrowed.escrow, ...(escrowed.other_service ? { other_service: escrowed.other_service } : {}) }
      : tx.tipHandle ? { handle: tx.tipHandle } : null;
    if (!tip) return tx;
    changed = true;
    return { ...tx, tip };
  });
  return changed ? marked : transfers;
}

// Received tips (web/README.md, Activity). A payment into this wallet is a
// tip by the address it paid: one the wallet handed the names service for
// an X account (`tip_via` in its history, kept in the keyfile and its
// backups), in a bundle (a tip paid to the handle directly) or in a claim
// (a claimed tip's payout, `claimed`). The handle shown is the one this
// browser keeps for the account (`accountHandles`), or none when it keeps
// none for it: "Tip via X".
export const CLAIMED_TIP = "Claimed";
export function receivedTipLabel(tip) {
  return tip?.handle ? `Tip via @${tip.handle}` : "Tip via X";
}

// Activity's transfers with each received tip marked (`receivedTip`, `{
// handle, claimed }`) from its `tipVia` (`{ account, claimed }`), the
// handle the account's in `accounts` (`accountHandles`), and, for a claimed
// tip whose sent time this browser keeps (`times`, `tipSentTimes`), when
// it was sent (`sent`, ISO, `receivedTipSent`): the transfers themselves
// when none is.
export function markReceivedTips(transfers, accounts = {}, times = null, now = Date.now()) {
  let changed = false;
  const marked = transfers.map((tx) => {
    const via = tx.tipVia;
    if (tx.direction !== "INCOMING" || !via || !isAccountId(via.account)) return tx;
    changed = true;
    const handle = Object.hasOwn(accounts, via.account) ? accounts[via.account] : null;
    const sent = via.claimed === true ? receivedTipSent(times, tx, now) : null;
    return { ...tx, receivedTip: { handle, claimed: via.claimed === true, ...(sent ? { sent } : {}) } };
  });
  return changed ? marked : transfers;
}

// How often Activity's refresh asks the names service about tips, at most
// (the tips sent, and the payouts to collect for each linked handle and the
// handles linked before, `payoutEntries`), and how often a linked name's
// bundles are looked at.
export const TIP_CHECK_MS = 20 * 1000;
export const TOP_UP_MS = 60 * 1000;
// How often, at most, a refresh collects again while a payout collected is
// still arriving (its coin pending its sigil): its landing is then told to
// the service within seconds, not a TIP_CHECK_MS later.
export const PAYOUT_CHECK_MS = 5 * 1000;
// After a claim (the dialog's or the sync's), for TIP_WATCH_FOR_MS, and
// while a payout collected is arriving, the tips' sync runs every
// TIP_WATCH_MS rather than every TIP_CHECK_MS: it lists the linked
// handles' tips (claiming any that reached the service since) and collects
// their payouts, so a payout the service is still making, or a tip that
// lands at the service just after the link, shows within seconds.
export const TIP_WATCH_MS = 4 * 1000;
export const TIP_WATCH_FOR_MS = 2 * 60 * 1000;
// Top up once fewer than this share of the service's maximum are unused.
export function topUpLow(maxBundles) {
  return Math.max(1, Math.ceil(Number(maxBundles || 0) / 2));
}

// The most X handles one wallet links (Contacts, You): a sixth is
// refused.
export const MAX_LINKED_HANDLES = 5;
// The words for a link refused at the cap, and for one already made.
export const LINK_CAP_MESSAGE = `This wallet already receives tips for ${MAX_LINKED_HANDLES} X handles, the most it can. Nothing was linked.`;
export function alreadyLinkedMessage(handle) {
  return `Tips to @${handle} already arrive in this wallet. Nothing was changed.`;
}
// What linking a handle tells the tip service, said before the user agrees.
export function linkPrivacy(handle) {
  return `The tip service will know this wallet belongs to @${handle}.`;
}

// A tip handle entry, `{ handle, id }`: an X handle (lowercase) and the
// numeric id of the account that held it, whose name key the wallet uses.
function entryOf(value) {
  if (!value || typeof value !== "object") return null;
  const { handle, id } = value;
  if (typeof handle !== "string" || !HANDLE.test(handle) || handle !== handle.toLowerCase() || !isAccountId(id)) return null;
  return { handle, id };
}
const same = (a, b) => a.handle === b.handle && a.id === b.id;
const listOf = (value) => {
  const entries = [];
  for (const item of Array.isArray(value) ? value : []) {
    const entry = entryOf(item);
    if (entry && !entries.some((e) => same(e, entry))) entries.push(entry);
  }
  return entries;
};

// The entries whose payouts Activity's sync collects (`collect_payouts`):
// every one linked to this wallet, and each one linked to it before
// (`owed`), whose payouts the service lists the account's key until it has
// them all, whoever the handle names now. Each once, the linked ones first.
export function payoutEntries(handles) {
  return listOf([...(handles?.links ?? []), ...(handles?.owed ?? [])]);
}

// The handle this browser keeps for each X account, by its id: a linked
// one's, else the one it was owed under last. What a received tip is
// labelled with (`markReceivedTips`).
export function accountHandles(handles) {
  const map = Object.create(null);
  for (const entry of handles?.owed ?? []) map[entry.id] = entry.handle;
  for (const entry of handles?.links ?? []) map[entry.id] = entry.handle;
  return map;
}

// The tip handles a wallet keeps in this browser, `{ links, owed }`: the
// entries linked to it (`links`, at most MAX_LINKED_HANDLES) and those its
// accounts' name keys may still be owed payouts under (`owed`), from the two
// saved values as read (JSON text, or null when unset). Anything that does
// not read as an entry is left out: a value saved in another shape reads as
// none.
export function tipHandles(savedLinks, savedOwed) {
  const read = (text) => {
    try { return JSON.parse(text); } catch { return null; }
  };
  return { links: listOf(read(savedLinks)).slice(0, MAX_LINKED_HANDLES), owed: listOf(read(savedOwed)) };
}

// Whether linking the account `id` would take the wallet past the cap: it
// is not linked already, and MAX_LINKED_HANDLES are.
export function linkFull(handles, id) {
  return !handles.links.some((e) => e.id === id) && handles.links.length >= MAX_LINKED_HANDLES;
}

// Whether the account `id` is linked to this wallet.
export function linkedAccount(handles, id) {
  return handles.links.find((e) => e.id === id) ?? null;
}

// Every change to `{ links, owed }` is one of the four below, applied to the
// pair as saved at the moment it is written (main.jsx, `updateTipHandles`).
// Each returns the pair it was given when it changes nothing, and only
// `settled` ever takes an entry out of both: an entry the wallet may be
// owed payouts under stays in one or the other until the service says
// nothing is left there.
const withOwed = (owed, entry) => (owed.some((e) => same(e, entry)) ? owed : [...owed, entry]);

// `entry` linked, as a claim's registration binds it to this wallet's key
// for the account: an account linked already under another handle (it
// renamed) is linked under this one, its old handle owed; another account
// linked under this handle (it renamed, and X gave the handle on) is
// linked no more, and owed. Past the cap (`linkFull`) nothing changes: the
// caller refuses first.
export function linkedTo(handles, entry) {
  if (handles.links.some((e) => same(e, entry))) return handles;
  if (linkFull(handles, entry.id)) return handles;
  let owed = handles.owed;
  const links = [];
  let placed = false;
  for (const e of handles.links) {
    if (e.id === entry.id) {
      owed = withOwed(owed, e);
      if (!placed) links.push(entry);
      placed = true;
    } else if (e.handle === entry.handle) {
      owed = withOwed(owed, e);
    } else links.push(e);
  }
  if (!placed) links.push(entry);
  return { links, owed };
}

// `entry` linked no more, as the service says when another wallet holds
// the handle (`key`, `not_registered`): it becomes owed, since its claims'
// payouts may still be listed to the account's key. Nothing changes when it
// is not linked by now.
export function unlinked(handles, entry) {
  if (!handles.links.some((e) => same(e, entry))) return handles;
  return { links: handles.links.filter((e) => !same(e, entry)), owed: withOwed(handles.owed, entry) };
}

// `entry` collected on, before a claim is made for it again: kept as owed
// unless it is linked.
export function collecting(handles, entry) {
  if (handles.links.some((e) => same(e, entry)) || handles.owed.some((e) => same(e, entry))) return handles;
  return { links: handles.links, owed: [...handles.owed, entry] };
}

// `entry` settled: the service owes the account's key nothing there
// (`releases`), so it is no longer collected, unless it is linked.
export function settled(handles, entry) {
  if (handles.links.some((e) => same(e, entry)) || !handles.owed.some((e) => same(e, entry))) return handles;
  return { links: handles.links, owed: handles.owed.filter((e) => !same(e, entry)) };
}

// Whether collecting a handle failed with the service's word that this
// wallet's key is owed nothing there (`key`, `not_registered`): it lists the
// key no payout under a handle bound to another key, and the key, no longer
// bound, can claim nothing new there. Any other failure says nothing.
export function releases(error) {
  return error?.namesCode === "key" || error?.namesCode === "not_registered";
}

// The question a wallet restored here is asked once, where the network has
// a names service: which X handles, if any, it linked. Kept in the wallet's
// browser metadata (`RESTORE_KEY`), written by the restore
// (client-wallet.js) and changed in one way only (main.jsx,
// `updateRestore`), on the value as saved then. A question is `{ state,
// handles?, install }`, `state` one of:
//
// - `"ask"` (`RESTORE_ASKED`): not answered yet, asked again after a reload;
// - `"none"` (`RESTORE_NONE`): answered "I didn't link one": no handle is
//   asked of the service, and only the X accounts the restored keyfile
//   records (`savedAccounts`), if any, are recovered as below, after which
//   the question is dropped;
// - `"owed"` (`RESTORE_OWED`), with `handles`: the handles entered, their
//   recovery owed: the sync asks the service which of them this wallet's
//   keys hold (`ownAccount`: the account a handle names, whose key this
//   wallet derives for it), takes up the addresses each such account's
//   uploads named (`recover`) and collects every payout the service keeps
//   for its key under any handle (`collectOwed`), and does the same for
//   every account the restored keyfile records (`savedAccounts`) whether
//   or not a typed handle names it, until all succeed, then
//   saves the handles held as linked, with the handles of payouts still
//   arriving (`restoredHandles`), and drops the question;
//
// or none: never asked (a wallet created here), or done. `install` is the
// keyfile instance of the restore that asked it (wallet-view.js: made
// afresh by every restore and import), kept with its answer, so
// an answer settles only the question of the same restore, and stands only
// while the wallet that restore installed is the one installed
// (`restoreShown`).
export const RESTORE_KEY = "glass_x_restore";
export const RESTORE_ASKED = "ask";
export const RESTORE_NONE = "none";
export const RESTORE_OWED = "owed";

// The question a restore whose keyfile instance is `install` asks.
export function restoreAsked(install) {
  return { state: RESTORE_ASKED, install: typeof install === "string" ? install : null };
}

const handleList = (value) => Array.isArray(value) && value.length > 0 && value.length <= MAX_LINKED_HANDLES
  && value.every((h) => normaliseHandle(h) === h) && new Set(value).size === value.length;

// The question as saved (JSON text, or null when unset): one of the values
// above, or null for anything else.
export function restoreQuestion(saved) {
  let value;
  try { value = JSON.parse(saved); } catch { return null; }
  if (!value || typeof value !== "object") return null;
  const install = typeof value.install === "string" ? value.install : value.install === null ? null : undefined;
  if (install === undefined) return null;
  if (value.state === RESTORE_ASKED || value.state === RESTORE_NONE) return { state: value.state, install };
  return value.state === RESTORE_OWED && handleList(value.handles) ? { state: RESTORE_OWED, handles: [...value.handles], install } : null;
}

// The text a question is saved as (`restoreQuestion` reads it back).
export function restoreSaved(question) {
  return JSON.stringify(question.state === RESTORE_OWED ? { state: RESTORE_OWED, handles: question.handles, install: question.install } : { state: question.state, install: question.install });
}

// Whether `question` is open: asked and not answered yet.
export function restoreOpen(question) {
  return question?.state === RESTORE_ASKED;
}

// The question that stands for the wallet shown, of the one `saved` and
// the one this page holds unsaved (`held`, a restore's question it could not
// save, client-wallet.js `heldAsk`), under `install`, the keyfile instance
// of that wallet (client-wallet.js, `names.install`). The held one is the
// newest restore's: it stands unless what is saved is that same restore's
// question (the same instance), saved or answered since. With none held,
// what is saved stands only under the instance of the wallet open now: an
// answer saved by an earlier restore, the wallet since restored again
// (another tab's restore, whose question that tab alone may hold), stands
// for nothing. An answer saved by an earlier restore never settles a later
// one's question, and a question under no instance is no restore's.
export function restoreShown(saved, held, install) {
  const current = held ? held.install : install;
  if (saved && typeof current === "string" && saved.install === current) return saved;
  return held ?? null;
}

// The question answered with `handles` (an array; none or empty: none was
// linked), under the same restore. Only an open question is answered: one
// answered already, in another tab say, is left as it is.
export function restoreAnswered(question, handles) {
  if (!restoreOpen(question)) return question;
  return handleList(handles) ? { state: RESTORE_OWED, handles: [...handles], install: question.install } : { state: RESTORE_NONE, install: question.install };
}

// The handles whose recovery is owed, or null.
export function restoreOwed(question) {
  return question?.state === RESTORE_OWED ? question.handles : null;
}

// The handles an answered question has the sync look up (`restoreOwed`),
// none for "I didn't link one" (`[]`), or null while it is not answered:
// an answer either way also has the sync recover the X accounts the
// restored keyfile records (`savedAccounts`), whoever holds their handles
// now.
export function restoreRecovery(question) {
  if (question?.state === RESTORE_NONE) return [];
  return restoreOwed(question);
}

// The question once the recovery its answer owes for `handles` is done
// (`restoreRecovery`): gone. Left as it is when it is no longer that one.
export function restoreDone(question, handles) {
  const owed = restoreRecovery(question);
  return owed && Array.isArray(handles) && owed.join(" ") === handles.join(" ") ? null : question;
}

// The tip handles once a restored wallet's typed handles are taken up,
// decided on the pair as saved when it is written: each of `found` (`{
// handle, id }`, a typed handle the service says an account of this
// wallet's key holds) linked, as a claim's registration links one, while
// the cap leaves room (`linkFull`), else collected on as owed. A typed
// handle no key of this wallet's holds is not in `found`, and so never
// linked on the user's word. `payouts`, what collecting by each account's
// key alone found (`collectOwed`, each with its `account`), adds the
// handle of each payout not settled yet (not credited, or credited without
// the service confirming it was told, `acknowledged`) to the owed list,
// under that account, so the sync goes on collecting there until the
// service has let it go.
export function restoredHandles(handles, found, payouts = []) {
  let after = handles;
  for (const entry of Array.isArray(found) ? found : []) {
    const e = entryOf(entry);
    if (!e) continue;
    after = linkFull(after, e.id) ? collecting(after, e) : linkedTo(after, e);
  }
  for (const payout of Array.isArray(payouts) ? payouts : []) {
    const e = entryOf({ handle: payout?.handle, id: payout?.account });
    if (e && !payoutSettled(payout)) after = collecting(after, e);
  }
  return after;
}

// The handles typed this browser would link no more of past the cap, of
// `found` linked on the pair `handles`: those `restoredHandles` collects on
// only.
export function restoreOverCap(handles, found) {
  let after = handles;
  const over = [];
  for (const e of found) {
    if (linkFull(after, e.id)) over.push(e.handle);
    else after = linkedTo(after, e);
  }
  return over;
}

// Whether a collected payout (`collect`, `collectOwed`) is settled: credited
// here and its acknowledgement confirmed by the service, which then lists it
// no more. A payout credited but not acknowledged is still the service's to
// let go, and is collected again.
export function payoutSettled(payout) {
  return payout?.state === "credited" && payout.acknowledged === true;
}

// The handle typed in the restore's question, with or without its `@`,
// lowercased; null for anything else.
export function typedHandle(value) {
  return normaliseHandle(value);
}

// The handles typed in the restore's question, as a pasted tip list reads
// them (tip-batch.js): separated by commas or spaces, each with or without
// its `@`, lowercased, each once: `{ handles, invalid, tooMany }`, `invalid`
// what was typed that is no handle, kept as typed, and `tooMany` whether
// more were typed than a wallet links.
export function typedHandles(value) {
  const handles = [];
  const invalid = [];
  for (const entry of String(value ?? "").split(/[\s,]+/u).filter(Boolean)) {
    const handle = normaliseHandle(entry);
    if (!handle) invalid.push(entry);
    else if (!handles.includes(handle)) handles.push(handle);
  }
  return { handles, invalid, tooMany: handles.length > MAX_LINKED_HANDLES };
}
export const RESTORE_TOO_MANY = `Enter at most ${MAX_LINKED_HANDLES} X handles.`;

// The route a tip to `found` (a handle as `names.resolve` answered) is
// confirmed for, as `GlassWallet.tip` and `tip_many` take it: escrow; the
// kept address shown; or, for a registered handle shown with no address
// (no bundle kept yet: the tip takes one), the account and name key shown.
export function confirmedRoute(found) {
  if (!found?.registered) return { route: "escrow", address: null };
  if (found.address) return { route: "registered", address: found.address };
  return { route: "account", address: null, user_id: found.user_id, key: found.key };
}

// The words for a restore's question this browser could not save at all,
// which it shows until storage takes it. An answer to the question is
// never waited on and says nothing: the page holds it until it is saved
// (main.jsx, `answerRestore`).
export const RESTORE_UNSAVED = "This browser could not save this question, so it is not asked again after you leave. Free some browser storage.";

// `@a`, `@a and @b`, `@a, @b and @c`.
function handlesText(handles) {
  const named = handles.map((h) => `@${h}`);
  return named.length > 1 ? `${named.slice(0, -1).join(", ")} and ${named.at(-1)}` : named[0] ?? "";
}

// The words for typed handles the service does not bind to a key of this
// wallet's (one handle, or several).
export function notLinkedMessage(handles) {
  const list = Array.isArray(handles) ? handles : [handles];
  return list.length > 1
    ? `${handlesText(list)} are not linked to this wallet. Sign in with X to link them.`
    : `${handlesText(list)} is not linked to this wallet. Sign in with X to link it.`;
}

// The words for typed handles of this wallet's that the cap left unlinked.
export function overCapMessage(handles) {
  return `${handlesText(handles)} ${handles.length > 1 ? "were" : "was"} not linked: this wallet already receives tips for ${MAX_LINKED_HANDLES} X handles. Tips claimed before still arrive.`;
}

// The claim, as states the claim screen shows. `names` is the wallet's side
// (`register(code, id, replace)`, `keep(handle, id, link)`, `topUp(handle,
// id)`, `waitingTips(handle, id)`, `claimTips(handle, id)`, and `full(id)`,
// whether linking the account `id` would pass the cap), each a promise;
// `id` is the X account's numeric id, whose name key signs every call made
// for the handle. `keep` saves the entry with the wallet before anything is
// claimed for it (`linkedTo` when `link`, else `collecting`), and fails
// when it cannot. `onState` hears every state as it is entered, the last
// one also returned:
//
// - `{ step: "linking", handle, id }` while the sign-in's code is registered;
// - `{ step: "full", handle, id, message }`: the wallet links as many
//   handles as it can (`LINK_CAP_MESSAGE`), and nothing was registered;
// - `{ step: "bound", handle, id, code }`: the X account is bound to another
//   wallet, and the user is asked before `replace` is set;
// - `{ step: "claiming", handle, id }` while tips are listed, then
//   `{ step: "claiming", handle, id, rows }` while those listed are
//   claimed (`claimRows`, the waiting ones `claiming`): the service sweeps
//   one tip at a time, so many take a while;
// - `{ step: "claimed", handle, id, rows }`, the outcome (`claimRows`);
// - `{ step: "failed", outcome, message }` for a sign-in to make again;
// - `{ step: "error", handle, id, message, retry }`, `retry` what to run
//   again (`{ code, replace }` before the account is linked, `{ claim,
//   link }` when the link it made could not be saved, else `{ claim }`);
// - `{ step: "changed", handle, message }` when a step was refused because
//   the wallet it was begun for is not the one installed now
//   (`walletChanged`): nothing was done there, and nothing is retried.
export async function linkAndClaim(names, { code, handle, id, replace = false }, onState = () => {}) {
  const enter = (state) => (onState(state), state);
  if (await Promise.resolve(names.full?.(id)).catch(() => false)) return enter({ step: "full", handle, id, message: LINK_CAP_MESSAGE });
  enter({ step: "linking", handle, id });
  let registration;
  try {
    registration = await names.register(code, id, replace);
  } catch (error) {
    if (error?.walletChanged) return enter(changed(handle));
    if (error?.namesCode === "bound" && !replace) return enter({ step: "bound", handle, id, code });
    if (error?.namesCode === "code" || error?.namesCode === "account") return enter({ step: "failed", outcome: "expired", message: namesErrorMessage(error) });
    // Nothing to retry against this service: the wallet is another network's.
    if (error?.namesCode === "network") return enter({ step: "failed", outcome: "network", message: namesErrorMessage(error) });
    return enter({ step: "error", handle, id, message: namesErrorMessage(error, handle), retry: { code, replace } });
  }
  // The handle as X spells it, read as any handle is: anything else the
  // service answers is not shown or saved.
  const linked = normaliseHandle(registration?.account?.handle) ?? handle;
  return claim(names, linked, onState, { linked: true, link: true, id });
}

function changed(handle) {
  return { step: "changed", handle, message: WALLET_CHANGED };
}

// The words for a claim whose handle could not be saved with the wallet:
// nothing was claimed, so no payout is left in no record.
export function keepFailedMessage(handle) {
  return `This browser could not save @${handle} with this wallet, so nothing was claimed. Free some browser storage, then retry.`;
}

// List and claim the tips waiting for `handle`, which this wallet's name key
// for the account `id` is linked to. The entry is saved with the wallet
// first (`keep`; linked when `link`, as right after its registration): a
// payout claimed is collected only for an entry saved here, so when the
// save fails nothing is claimed. Its bundles are then topped up, best
// effort.
export async function claim(names, handle, onState = () => {}, { linked = false, link = false, id } = {}) {
  const enter = (state) => (onState(state), state);
  enter({ step: "claiming", handle, id, linked });
  try {
    await names.keep(handle, id, link);
  } catch (error) {
    // Storage is not to blame when the wallet changed: say that instead.
    if (error?.walletChanged) return enter(changed(handle));
    if (error?.linkFull) return enter({ step: "full", handle, id, message: LINK_CAP_MESSAGE });
    return enter({ step: "error", handle, id, linked, message: keepFailedMessage(handle), retry: { claim: true, link } });
  }
  await Promise.resolve(names.topUp(handle, id)).catch(() => {});
  let waiting;
  try {
    waiting = await names.waitingTips(handle, id);
  } catch (error) {
    if (error?.walletChanged) return enter(changed(handle));
    return enter({ step: "error", handle, id, linked, message: namesErrorMessage(error, handle), retry: { claim: true } });
  }
  let claims = { attempts: [], payouts: [] };
  // A claim also collects the payouts of earlier claims (`claim_tips`).
  if (waiting.some((t) => t.state === "waiting" || t.payout)) {
    enter({ step: "claiming", handle, id, linked, rows: claimRows(waiting, {}, { inFlight: true }) });
    try {
      claims = await names.claimTips(handle, id);
    } catch (error) {
      if (error?.walletChanged) return enter(changed(handle));
      return enter({ step: "error", handle, id, linked, message: namesErrorMessage(error, handle), retry: { claim: true } });
    }
  }
  return enter({ step: "claimed", handle, id, linked, rows: claimRows(waiting, claims) });
}

// A claim's rows: one per tip, for every escrow the service listed for the
// handle and every one the claim (`claims`, `claim_tips`: `{ attempts,
// payouts }`, read from a listing of its own) claimed or collected, a tip
// arriving between the two included. Many tips from one sender are a row
// each: every tip is an escrow of its own. A row is `{ escrow, amount,
// state, coin?, to?, message?, sentAt? }`: `coin` the payout's coin (hex)
// once a claim's answer or a listing named it, `to` the address of this
// wallet's the claim named for the payout (hex), `message` why a `failed`
// row was not claimed, `sentAt` when the tip was sent (Unix seconds) as
// the service's listing says (`tipped_at`, `sentTime`), for display only.
// Its state moves only by `claimRowAfter`, on these events:
//
// | event (what says it)                         | listed, claiming | failed   | arriving  | closed    | confirmed |
// |----------------------------------------------|------------------|----------|-----------|-----------|-----------|
// | `claiming`: the claim is sent                | claiming         | claiming | —         | —         | —         |
// | `claimed`, accepted (`claimed` an amount)    | arriving         | arriving | —         | —         | —         |
// | `claimed`, refused closing it (`expired`,    | closed           | closed   | —         | —         | —         |
// |   `taken_back`, `claimed`)                   |                  |          |           |           |           |
// | `claimed`, anything else (refused, no answer)| failed           | failed   | —         | —         | —         |
// | `unclaimed`: the claim ended without it      | failed           | —        | —         | —         | —         |
// | `payout`, not credited (`arriving`, `failed`)| arriving         | arriving | arriving  | arriving  | —         |
// | `payout`, credited in this wallet            | confirmed        | confirmed| confirmed | confirmed | —         |
// | `received`: the wallet holds the row's coin  | confirmed        | confirmed| confirmed | confirmed | —         |
//
// (— : unchanged.) `listed` is a tip waiting at the service, `claiming`
// one the claim is asking for, `arriving` one claimed by this wallet whose
// payout is not in yet, `failed` one not claimed ("Not claimed", with
// why), `closed` one the service closed for this wallet (`claimed` before,
// `expired`, `taken_back`, shown with no amount), and `confirmed` one whose
// payout this wallet has credited. A payout listed to this wallet's key is
// its own claim's, whatever the claim's answer said (an answer lost, say),
// so it moves a failed or closed row on; and a credit the wallet itself
// verified, by the payout's coin (`payout` credited, or `received`), is
// terminal and wins over every other word: nothing moves a confirmed row.
// A payment to the address a claim named never counts: another copy of
// this wallet may have issued that address too.
const CLOSED = ["claimed", "expired", "taken_back"];
export function claimRowAfter(row, event) {
  if (row.state === "confirmed") return row;
  const open = row.state === "listed" || row.state === "claiming" || row.state === "failed";
  const coin = (value) => (typeof value === "string" && value ? { coin: value } : {});
  // The address of this wallet's the claim named for the payout (hex).
  const to = (value) => (typeof value === "string" && value ? { to: value } : {});
  const plain = ({ message, ...rest }) => rest;
  switch (event.type) {
    case "claiming":
      return open ? plain({ ...row, state: "claiming" }) : row;
    case "claimed": {
      if (!open) return row;
      const attempt = event.attempt;
      if (attempt.claimed !== null && attempt.claimed !== undefined) return plain({ ...row, ...coin(attempt.coin), ...to(attempt.address), amount: Number(attempt.claimed), state: "arriving" });
      if (CLOSED.includes(attempt.namesCode)) return plain({ ...row, amount: null, state: attempt.namesCode });
      return { ...row, state: "failed", message: attempt.namesCode ? namesErrorMessage({ namesCode: attempt.namesCode }) : attempt.error || "Not claimed" };
    }
    case "unclaimed":
      return row.state === "listed" || row.state === "claiming" ? { ...row, state: "failed", message: "Not claimed: try again" } : row;
    case "payout": {
      const payout = event.payout;
      const state = payout.state === "credited" ? "confirmed" : "arriving";
      return plain({ ...row, ...coin(payout.coin), ...to(payout.address ?? payout.to), amount: Number(payout.amount ?? row.amount), state });
    }
    case "received":
      return plain({ ...row, state: "confirmed" });
    default:
      return row;
  }
}

// `inFlight`: the claim is not answered yet, and a waiting tip's row is
// `claiming`.
export function claimRows(waiting, { attempts = [], payouts = [] } = {}, { inFlight = false } = {}) {
  const listed = new Map(waiting.map((tip) => [tip.escrow, tip]));
  const escrows = [...new Set([...listed.keys(), ...attempts.map((a) => a.escrow), ...payouts.map((p) => p.escrow)])];
  return escrows.map((escrow) => {
    const tip = listed.get(escrow);
    const attempt = attempts.find((a) => a.escrow === escrow);
    const payout = payouts.find((p) => p.escrow === escrow);
    let row = { escrow, amount: Number(attempt?.amount ?? tip?.amount ?? payout?.amount), state: "listed", ...sentAtOf(tip) };
    // As the service listed it: waiting, claimed by this wallet before with
    // its payout kept for it until it is in, or closed.
    if (tip?.payout) row = claimRowAfter(row, { type: "payout", payout: { ...tip.payout, state: "arriving" } });
    else if (tip && tip.state !== "waiting") row = { ...row, amount: null, state: tip.state };
    // The claim's own collection, then its claims.
    if (payout) row = claimRowAfter(row, { type: "payout", payout });
    if (attempt) row = claimRowAfter(claimRowAfter(row, { type: "claiming" }), { type: "claimed", attempt });
    return claimRowAfter(row, { type: inFlight ? "claiming" : "unclaimed" });
  });
}

// The rows once a claim made by the background sync (`claimTips`, its
// listing `waiting`) is in: rows shown already move by its payouts and
// claims through `claimRowAfter`, as any claim's answers move them, and a
// tip not shown yet is added as `claimRows` reads it. The rows themselves
// when none changes.
export function withClaim(rows, waiting, { attempts = [], payouts = [] } = {}) {
  const known = new Set(rows.map((r) => r.escrow));
  const claimed = new Map(attempts.map((a) => [a.escrow, a]));
  const moved = changedRows(withPayouts(withSentAt(rows, waiting), payouts), (row) => {
    const attempt = claimed.get(row.escrow);
    return attempt ? claimRowAfter(claimRowAfter(row, { type: "claiming" }), { type: "claimed", attempt }) : row;
  });
  const added = claimRows(waiting, { attempts, payouts }).filter((r) => !known.has(r.escrow));
  return added.length ? [...moved, ...added] : moved;
}

// The claim's state (`claimView` in main.jsx) once a tips' sync listed
// `waiting` for the linked entry `{ handle, id }` and claimed nothing: a
// tip claimed before whose payout the service still lists (`payout`, not
// yet acknowledged; a reload in between, say) is shown arriving, as
// `claimRows` reads it. Rows of this entry's claim shown already (`same`)
// gain the tips not among them; another claim's rows still on their way,
// or the dialog open on anything else (`open`), are left as they are.
// `prev` itself when nothing changes; the caller adds its session.
export function withListedPayouts(prev, { handle, id }, waiting, { same = false, open = false } = {}) {
  const listed = (Array.isArray(waiting) ? waiting : []).filter((t) => t?.payout && typeof t.escrow === "string");
  if (same) {
    const rows = withClaim(prev.rows, listed);
    return rows === prev.rows ? prev : { ...prev, rows };
  }
  if (open || !listed.length || (prev?.rows && !prev.rows.every(rowSettled))) return prev;
  return { step: "claimed", handle, id, linked: true, rows: claimRows(listed) };
}

// Activity's rows for the tips of a claim (`view`, `claimView`) whose
// payout is on its way (tips.js `claimRowAfter`: `arriving`), one per tip
// (`{ id, amount, arrivingTip: { handle, escrow } }`): Pending lists them
// with what waits on others until the wallet credits the payout, when the
// row turns confirmed and the received tip's own row takes its place. One
// row a tip: a payout the wallet already lists among `transfers` (handed
// over and kept until its sigil lands, "Not yet in balance", or credited a
// moment before the claim's row hears of it) has that row, marked as the
// tip it is (`markArrivingTips`), and none here. The two are matched by
// the address the claim named (`to`), which each claim issues afresh: the
// wallet's history names a coin by another value than a payout does. This
// decides only which row is shown, never that a payout is in (`received`).
// Each row also names when its tip was sent, where the listing said so
// (`sent`, ISO, `sentTime` checked against `now`, ms): it has not arrived.
export function arrivingTipRows(view, transfers = [], now = Date.now()) {
  if (view?.step !== "claimed" || !Array.isArray(view.rows)) return [];
  const paid = new Set((Array.isArray(transfers) ? transfers : []).filter((tx) => tx?.direction === "INCOMING" && addressKey(tx.counterparty)).map((tx) => addressKey(tx.counterparty)));
  return view.rows
    .filter((row) => row.state === "arriving" && Number.isFinite(row.amount) && !paid.has(addressKey(row.to)))
    .map((row) => ({ id: `arriving-tip:${row.escrow}`, amount: row.amount, arrivingTip: { handle: view.handle ?? null, escrow: row.escrow, ...sentOf(row.sentAt, now) } }));
}

// Activity's transfers with each incoming payment to the address a tip of
// the claim `view` still arriving named marked as a received tip, claimed
// (`receivedTip`, as `markReceivedTips` marks one from the wallet's
// history once it is credited): the row the wallet lists for a payout
// handed over but not in the balance yet then reads "Tip via @handle",
// and is the tip's only row (`arrivingTipRows`), with when its tip was
// sent where the claim's listing said so (`sent`, `receivedTipSent`). The
// transfers themselves when none is.
export function markArrivingTips(transfers, view, now = Date.now()) {
  if (view?.step !== "claimed" || !Array.isArray(view.rows)) return transfers;
  const arriving = new Map(view.rows.filter((row) => row.state === "arriving" && addressKey(row.to)).map((row) => [addressKey(row.to), row]));
  if (!arriving.size) return transfers;
  let changed = false;
  const marked = transfers.map((tx) => {
    if (tx.direction !== "INCOMING" || tx.receivedTip || !arriving.has(addressKey(tx.counterparty))) return tx;
    changed = true;
    return { ...tx, receivedTip: { handle: view.handle ?? null, claimed: true, ...sentOf(arriving.get(addressKey(tx.counterparty)).sentAt, arrivalOf(tx, now)) } };
  });
  return changed ? marked : transfers;
}

// When a received tip was sent (web/README.md, Activity). A claimed tip's
// row is placed by when its payout arrived, as any received payment's is,
// but shows when its sender tipped: that is the moment the tip was made,
// and the claim, which can come days later, only collected it. The time is
// the tip service's word (`tipped_at` in its listing of a handle's tips),
// read when a claim or a sync lists the handle's tips, so it is taken only
// as display and only as it can be: a finite, positive number of Unix
// seconds no later than the payout's own arrival (its row's `created`, or
// `now` for one not timed yet) plus SENT_SKEW_S, allowed for the service's
// clock running ahead of the one that timed the arrival. Anything else is
// ignored and the arrival time is shown, as it is for a tip with no sent
// time kept (an older tip, one claimed in another browser, a restore).
export const SENT_SKEW_S = 10 * 60;
export function sentTime(seconds, arrivalMs) {
  const value = typeof seconds === "number" ? seconds : NaN;
  if (!Number.isFinite(value) || value <= 0 || !Number.isFinite(arrivalMs)) return null;
  return value <= arrivalMs / 1000 + SENT_SKEW_S ? value : null;
}
const sentOf = (seconds, arrivalMs) => {
  const valid = sentTime(seconds, arrivalMs);
  const iso = valid === null ? null : isoTime(valid);
  return iso ? { sent: iso } : {};
};
const isoTime = (seconds) => {
  const date = new Date(seconds * 1000);
  return Number.isNaN(date.getTime()) ? null : date.toISOString();
};
// A transfer's arrival (ms): its `created`, or `now` for one not timed yet.
const arrivalOf = (tx, now) => {
  const at = typeof tx?.created === "string" ? Date.parse(tx.created) : NaN;
  return Number.isFinite(at) ? at : now;
};
// A listed tip's `tipped_at` as a claim row keeps it (`sentAt`): any finite
// positive number, checked against an arrival only where it is shown.
const sentAtOf = (tip) => (Number.isFinite(tip?.tipped_at) && tip.tipped_at > 0 ? { sentAt: tip.tipped_at } : {});
// The rows with the sent time of each listed tip (`waiting`) a row lacks.
function withSentAt(rows, waiting) {
  const listed = new Map((Array.isArray(waiting) ? waiting : []).filter((t) => typeof t?.escrow === "string").map((t) => [t.escrow, t]));
  return changedRows(rows, (row) => {
    if (row.sentAt !== undefined) return row;
    const sent = sentAtOf(listed.get(row.escrow));
    return sent.sentAt === undefined ? row : { ...row, ...sent };
  });
}

// The sent times of claimed tips this browser keeps for a wallet, in its
// browser metadata (main.jsx, `TIP_SENT_KEY`), never in its keyfile or
// backups: `{ [payout address, hex lowercase]: { at, saved } }`, `at` when
// the tip was sent (Unix seconds, the service's `tipped_at`), `saved` when
// it was kept (ms). Keyed by the address the claim named for the payout,
// which each claim issues afresh and which the wallet's history names as
// the received payment's counterparty (the same address its `tip_via`
// marks a claimed tip by), so the payout's row finds it from the moment
// the wallet lists the coin, on every reload. At most TIP_SENT_KEPT, the
// newest kept. Read from the saved value as read (JSON text, an object, or
// null); anything that does not read as one is left out, and the object
// has no prototype, so no key is read as something it inherits.
export const TIP_SENT_KEPT = 100;
// How long a sent time is kept for a payout the wallet does not list yet
// (one still on its way): `prunedTipSentTimes` drops it after that.
export const TIP_SENT_PENDING_MS = 24 * 3600 * 1000;
const PAYOUT_ADDRESS = /^[0-9a-f]{1,128}$/;
export function tipSentTimes(saved) {
  let value = saved;
  if (typeof value === "string") {
    try { value = JSON.parse(value); } catch { value = null; }
  }
  const times = Object.create(null);
  if (!value || typeof value !== "object" || Array.isArray(value)) return times;
  const kept = Object.entries(value)
    .filter(([key, entry]) => PAYOUT_ADDRESS.test(key) && entry && typeof entry === "object" && Number.isFinite(entry.at) && entry.at > 0 && Number.isFinite(entry.saved))
    .sort(([, a], [, b]) => b.saved - a.saved)
    .slice(0, TIP_SENT_KEPT);
  for (const [key, entry] of kept) times[key] = { at: entry.at, saved: entry.saved };
  return times;
}

// The sent times with those of `rows` (a claim's, `claimRows`) kept: each
// row with a payout address (`to`) and a sent time no later than `now`
// (ms) allows (`sentTime`) whose address keeps none or another. `times`
// itself when nothing changes, so nothing is written again.
export function withTipSentTimes(times, rows, now = Date.now()) {
  const added = [];
  for (const row of Array.isArray(rows) ? rows : []) {
    const key = addressKey(row?.to);
    const at = sentTime(row?.sentAt, now);
    if (!key || !PAYOUT_ADDRESS.test(key) || at === null) continue;
    if (Object.hasOwn(times, key) && times[key].at === at) continue;
    added.push([key, { at, saved: now }]);
  }
  if (!added.length) return times;
  return keptTimes([...Object.entries(times).filter(([key]) => !added.some(([k]) => k === key)), ...added]);
}

// The sent times without those no row needs any more: an entry is kept
// while the wallet lists a received payment to its address (`transfers`,
// the latest Activity read: a payment older than those never shows again),
// while `keep` names its address (a claim's payout still on its way), or
// for TIP_SENT_PENDING_MS after it was saved, so a payout that has not
// reached the wallet yet keeps it. `times` itself when nothing goes.
export function prunedTipSentTimes(times, transfers, { keep = [], now = Date.now() } = {}) {
  const listed = new Set((Array.isArray(transfers) ? transfers : []).filter((tx) => tx?.direction === "INCOMING").map((tx) => addressKey(tx.counterparty)).filter(Boolean));
  for (const address of keep) if (addressKey(address)) listed.add(addressKey(address));
  const entries = Object.entries(times);
  const left = entries.filter(([key, entry]) => listed.has(key) || now - entry.saved < TIP_SENT_PENDING_MS);
  return left.length === entries.length ? times : keptTimes(left);
}

function keptTimes(entries) {
  const result = Object.create(null);
  for (const [key, entry] of [...entries].sort(([, a], [, b]) => b.saved - a.saved).slice(0, TIP_SENT_KEPT)) result[key] = entry;
  return result;
}

// When the received tip `tx` was sent, as `times` keeps it for the address
// it paid (ISO), checked against its arrival (`sentTime`); null for none.
export function receivedTipSent(times, tx, now = Date.now()) {
  const key = addressKey(tx?.counterparty);
  if (!key || !times || !Object.hasOwn(times, key)) return null;
  return sentOf(times[key].at, arrivalOf(tx, now)).sent ?? null;
}

// An address as rows are compared by it (hex, any case); null for none.
const addressKey = (address) => (typeof address === "string" && address ? address.toLowerCase() : null);
export const ARRIVING_TIP = "Claimed · paying out";
export const ARRIVING_TIP_NOTE = "The tip service is paying this tip out to this wallet. It shows as received once it lands, usually within a minute or two.";

// Whether a claim row is settled: confirmed, or closed for this wallet.
export function rowSettled(row) {
  return row.state === "confirmed" || CLOSED.includes(row.state);
}

// The background claim (main.jsx, `claimInBackground`): while a handle is
// linked, each tips' sync lists the tips waiting for it (`waiting_tips`)
// and, when one of them is due, claims them (`claim_tips`). What it tried
// is kept in the page's memory alone, by escrow, `{ tries, next, done }`,
// so a tip whose claim keeps failing does not cost a fresh address on every
// sync: each claim that failed with no word that it never can succeed waits
// twice as long as the one before (two syncs, then four, ...), and after
// BACKGROUND_CLAIM_TRIES of them it is left to the claim the user opens
// (Request's settings, X handle), as is one the service refused for good
// (`done`). A reload starts afresh.
export const BACKGROUND_CLAIM_TRIES = 5;
// The service's answers to a claim that say claiming again cannot succeed:
// the escrow closed (`claimed`, `expired`, `taken_back`), the handle not this
// wallet's key's (`key`, `not_registered`), or the claim itself refused
// (`handle`, `signature`). Its other refusals reach the app as `refused`,
// like a `502` or `503` given after the claim was recorded, whose outcome is
// unknown: those are tried again, a bounded number of times.
const CLAIM_FINAL = ["claimed", "expired", "taken_back", "key", "not_registered", "handle", "signature"];

// The tips in `waiting` (a `waiting_tips` listing) the background claim is
// due to claim at `now` (ms): waiting, not past their expiry, and neither
// left alone nor waiting out a failure (`tried`).
export function claimableTips(waiting, tried, now) {
  return (Array.isArray(waiting) ? waiting : []).filter((tip) => {
    if (tip?.state !== "waiting" || typeof tip.escrow !== "string") return false;
    if (tip.expires_at && Number(tip.expires_at) * 1000 <= now) return false;
    const seen = tried[tip.escrow];
    return !seen || (!seen.done && now >= seen.next);
  });
}

// `tried` once a background claim at `now` answered `claims` (`claim_tips`),
// or failed whole (`claims` null) after `due` (the escrows it was made for)
// were found: a new object, the one given left as it is. An accepted claim
// is forgotten; a final refusal is `done`; any other failure counts a try.
export function afterBackgroundClaim(tried, claims, due, now) {
  const next = { ...tried };
  const failed = (escrow) => {
    const tries = (next[escrow]?.tries ?? 0) + 1;
    next[escrow] = { tries, next: now + TIP_CHECK_MS * 2 ** tries, done: tries >= BACKGROUND_CLAIM_TRIES };
  };
  if (!claims) {
    for (const tip of due) failed(tip.escrow);
    return next;
  }
  for (const attempt of claims.attempts ?? []) {
    if (attempt.claimed !== null && attempt.claimed !== undefined) delete next[attempt.escrow];
    else if (CLAIM_FINAL.includes(attempt.namesCode)) next[attempt.escrow] = { tries: (next[attempt.escrow]?.tries ?? 0) + 1, next: Infinity, done: true };
    else failed(attempt.escrow);
  }
  // A tip due that the claim did not get to (past MAX_CLAIMS, or gone from
  // its own listing) counts a try, so it cannot ask for claims for ever.
  for (const tip of due) if (!(claims.attempts ?? []).some((a) => a.escrow === tip.escrow)) failed(tip.escrow);
  return next;
}

// The rows after `payouts` (a collection's, `collect_payouts`,
// `collect_owed`, or a claim's) were found: the rows themselves when none
// changes.
export function withPayouts(rows, payouts) {
  const found = new Map((Array.isArray(payouts) ? payouts : []).filter((p) => typeof p?.escrow === "string").map((p) => [p.escrow, p]));
  return changedRows(rows, (row) => (found.has(row.escrow) ? claimRowAfter(row, { type: "payout", payout: found.get(row.escrow) }) : row));
}

// The rows once the wallet says which payout coins it holds (`received`,
// hex): the rows themselves when none changes.
export function withReceived(rows, received) {
  const held = new Set(Array.isArray(received) ? received : []);
  return changedRows(rows, (row) => (row.coin && held.has(row.coin) ? claimRowAfter(row, { type: "received" }) : row));
}

function changedRows(rows, step) {
  let changed = false;
  const next = rows.map((row) => {
    const after = step(row);
    if (after !== row) changed = true;
    return after;
  });
  return changed ? next : rows;
}

// The payout coins to ask the wallet about: those of rows not confirmed
// yet. None once every row is settled, so nothing more is asked.
export function coinsToCheck(rows) {
  return [...new Set((rows ?? []).filter((r) => r.state !== "confirmed" && r.coin).map((r) => r.coin))];
}

// The words for a claim row's state, beside its amount.
export const CLAIM_ROW_STATES = {
  claiming: "Claiming",
  arriving: "Arriving",
  confirmed: "Confirmed",
  failed: "Not claimed",
};
// A closed row's whole line, shown with no amount; `undefined` for a row
// that has one.
export function closedClaimRow(row) {
  switch (row.state) {
    case "claimed": return "A tip was claimed before";
    case "expired": return "A tip expired";
    case "taken_back": return "A tip was taken back by its sender";
    default: return undefined;
  }
}

// The headline of a claim: "2 tips, ₿ 30, arriving" while any is on its
// way, "…, arrived" once all are in, counting only those (never a closed
// row); and when none was waiting, says so, and that a tip just sent comes
// in by itself: while the handle is linked, the sync claims it once the
// tip service holds it.
export function claimSummary(handle, rows, format = String) {
  const coming = rows.filter((r) => r.state === "arriving" || r.state === "confirmed");
  if (!coming.length) {
    return rows.length ? `No tips are waiting for @${handle} now` : `No tips are waiting for @${handle}. A tip just sent can take a minute to show up; it will arrive here by itself.`;
  }
  const total = coming.reduce((sum, r) => sum + r.amount, 0);
  const arrived = coming.every((r) => r.state === "confirmed");
  return `${coming.length} tip${coming.length === 1 ? "" : "s"}, ${format(total)}, ${arrived ? "arrived" : "arriving"}`;
}

// The claim dialog's line while a claim is in flight: how many tips it is
// claiming, once they are listed (`rows`).
export function claimingLine(handle, rows) {
  const claiming = (rows ?? []).filter((r) => r.state === "claiming").length;
  return claiming ? `Claiming ${claiming} tip${claiming === 1 ? "" : "s"} to @${handle}…` : `Looking for tips to @${handle}…`;
}

// The claim dialog's pointer to Activity, once nothing more is on its way
// (no tip waited, or every row is settled); empty while one is.
export function claimActivityNote(rows) {
  return rows.every(rowSettled) ? "Received tips show in Activity." : "";
}

// Whether a claim has brought anything into the balance: the time to ask
// for a backup.
export function claimLanded(rows) {
  return rows.some((r) => r.state === "confirmed");
}

// Linking a handle pays nothing by itself; the faucet's campaign pays its
// own sign-in claims, under its own rules. After a link, the claim dialog
// points there (`faucetAfterLink`), saying neither an amount nor that the
// account qualifies.
export const FAUCET_AFTER_LINK = "Linking doesn't pay coins. You can get coins from the faucet with this X account.";

// Whether the claim dialog's `state` offers the faucet after a link: a
// claim's outcome right after this wallet registered the handle
// (`registered`), on a network with a faucet (`faucet`) whose status, as
// the app last read it (`status`, null when it could not be read), runs a
// campaign that takes sign-ins with X today; and only for a wallet with no
// claim of its own yet: `claims`, what the claim tokens kept here leave to
// ask for (null until known), names none held or signed in for, and no ask
// of the faucet's (`asks`) is on record.
export function faucetAfterLink(state, { faucet, status, providers = [], claims, asks = [] }) {
  return state?.step === "claimed" && state.registered === true && Boolean(faucet)
    && offersSignInClaims(status) && running(status) !== null && status.places !== 0 && providers.includes("x")
    && Boolean(claims) && !claims.enrolled && !claims.claimable && asks.length === 0;
}

// X profiles (web/README.md, Tips to X handles): the display name, the
// handle in X's case and the picture of a handle's X account, which the tip
// service reads from the link-preview tags of X's public profile page and
// relays (`GET <names>/profile/<handle>`, its picture at `…/picture`), so
// this browser never reaches X. They are display only: the handle stays the
// identity, and a name or picture proves nothing about who holds it.

// The service's profile of `handle` (lowercase) and its picture.
export function profileUrl(base, handle) {
  return `${String(base).replace(/\/+$/, "")}/profile/${encodeURIComponent(handle)}`;
}
export function pictureUrl(base, handle) {
  return `${profileUrl(base, handle)}/picture`;
}

// The longest display name kept; X's own limit is 50 characters.
const NAME_CHARS = 64;

// A display name as a remote party gave it (the tip service's profile or
// lookup, or one saved from either), for showing, cleaned as the service and
// the wallet clean it (glass_wallet::names::display_name): control
// characters, the zero-width space, the direction marks, the bidi
// embeddings, overrides and isolates, and the byte-order mark dropped, so a
// name cannot reorder or hide what is shown beside it; the zero-width joiner
// and non-joiner dropped from its start and end; at most NAME_CHARS
// characters. Inside the name the joiners stay: emoji such as a family or a
// technologist and scripts like Persian need them, and they only join
// characters within the name, so they cannot reorder or hide what is beside
// it (the identity shown beside it is the @handle).
const HIDDEN = /[\p{Cc}\u200b\u200e\u200f\u202a-\u202e\u2066-\u2069\ufeff]/gu;
// The end is trimmed only after the cap: on the uncapped name a run of
// joiners would make the end match retry from each of them.
const JOINERS_BEFORE = /^[\u200c\u200d]+/u;
const JOINERS_AFTER = /[\u200c\u200d]+$/u;
export function displayName(name) {
  const kept = String(name ?? "").replace(HIDDEN, "").replace(JOINERS_BEFORE, "");
  return Array.from(kept).slice(0, NAME_CHARS).join("").replace(JOINERS_AFTER, "");
}

// One lookup of `handle` (lowercase) at the names service `base`, as Send's
// check makes it: `{ state: "found", handle, name, picture }` (`handle` in
// X's case, `picture` its relay URL or null), `{ state: "missing", handle }`
// when the service says X has no such account, or `{ state: "unavailable",
// handle }` for anything else: the lookup off, X out of reach, an answer
// that does not read, or none within `timeoutMs`. A tip can still be sent
// then; only `missing` stops one.
export async function lookupProfile(base, handle, { fetch: get = globalThis.fetch, timeoutMs = 8000 } = {}) {
  const unavailable = { state: "unavailable", handle };
  if (!base || !HANDLE.test(String(handle ?? "")) || typeof get !== "function") return unavailable;
  const controller = typeof AbortController === "function" ? new AbortController() : null;
  const timer = setTimeout(() => controller?.abort(), timeoutMs);
  try {
    const response = await get(profileUrl(base, handle), { signal: controller?.signal, credentials: "omit" });
    const body = await response.json().catch(() => null);
    // Only the service's own word: a 404 from a service without this route
    // says nothing about X.
    if (response.status === 404 && body?.error === "not_found") return { state: "missing", handle };
    if (!response.ok || typeof body?.handle !== "string" || body.handle.toLowerCase() !== handle || !HANDLE.test(body.handle)) return unavailable;
    return {
      state: "found",
      handle: body.handle,
      name: typeof body.name === "string" ? displayName(body.name) : "",
      picture: body.picture === true ? pictureUrl(base, handle) : null,
    };
  } catch {
    return unavailable;
  } finally {
    clearTimeout(timer);
  }
}

// The X account the tip pad shows for a handle, from its route `found`
// (`resolve`: `{ registered, handle, name }`) and its live profile `live`
// (`lookupProfile`). An escrowed tip goes to whoever holds the handle when
// they claim it, so the handle's live profile is theirs. A registered
// handle's address pays the account the handle was bound to when that
// account signed in, which may no longer hold the handle on X: the pad shows
// that account's own name, as the tip service keeps it with the binding (by
// X id, `{ state: "registered", handle, name, picture: null }`), never the
// live profile of whoever holds the handle now. A handle X says does not
// exist (`missing`) is not paid either way.
export function tipProfile(found, live) {
  const handle = found?.handle;
  if (live?.state === "missing") return { state: "missing", handle };
  if (!found?.registered) return live?.state === "found" && live.handle?.toLowerCase() === handle ? live : { state: "unavailable", handle };
  return { state: "registered", handle, name: typeof found.name === "string" ? displayName(found.name) : "", picture: null };
}

// The words for a handle X says does not exist.
export function noXAccount(handle) {
  return `No X account called @${handle}`;
}

// The most profiles a wallet keeps in this browser; past it the oldest go.
export const PROFILES_KEPT = 200;

// The profiles of tipped handles a wallet keeps in this browser (`{ [handle
// lowercase]: { handle, name, picture, at } }`, `picture` whether the service
// had one, `at` when it was saved, ms), from the saved value as read (JSON
// text, an object, or null). Anything that does not read as one is left out.
//
// Profiles are keyed by handle, and `__proto__` and `constructor` are
// handles too: every profiles object here has no prototype, and is read
// through `savedProfile`, so no handle is ever read as, or written to,
// something an object inherits.
export function tipProfiles(saved) {
  let value = saved;
  if (typeof value === "string") {
    try { value = JSON.parse(value); } catch { value = null; }
  }
  const profiles = Object.create(null);
  if (!value || typeof value !== "object" || Array.isArray(value)) return profiles;
  for (const [key, p] of Object.entries(value)) {
    if (!HANDLE.test(key) || key !== key.toLowerCase() || !p || typeof p !== "object") continue;
    if (typeof p.handle !== "string" || p.handle.toLowerCase() !== key || typeof p.name !== "string") continue;
    profiles[key] = { handle: p.handle, name: displayName(p.name), picture: p.picture === true, at: Number.isFinite(p.at) ? p.at : 0 };
  }
  return profiles;
}

// The profile saved for `handle` (lowercase), if any: an own entry only.
export function savedProfile(profiles, handle) {
  return profiles && Object.hasOwn(profiles, handle) ? profiles[handle] : undefined;
}

// The profiles with `profile` (a found lookup, `lookupProfile`, or a
// registered account's name, `tipProfile`) saved as a tipped handle's, at
// `now` (ms), keeping the newest PROFILES_KEPT. Returns `profiles` itself
// when nothing it shows changes, so an unchanged profile is not written
// again; anything else changes nothing.
export function rememberProfile(profiles, profile, now = Date.now()) {
  if ((profile?.state !== "found" && profile?.state !== "registered") || typeof profile.handle !== "string" || !HANDLE.test(profile.handle)) return profiles;
  const key = profile.handle.toLowerCase();
  const next = { handle: profile.handle, name: displayName(profile.name), picture: !!profile.picture, at: now };
  const before = savedProfile(profiles, key);
  if (before && before.handle === next.handle && before.name === next.name && before.picture === next.picture) return profiles;
  const kept = Object.entries(profiles).filter(([k]) => k !== key);
  kept.push([key, next]);
  kept.sort(([, a], [, b]) => b.at - a.at);
  const result = Object.create(null);
  for (const [k, v] of kept.slice(0, PROFILES_KEPT)) result[k] = v;
  return result;
}

// The X handles a wallet starts its saved X contacts with.
export const STARTER_X_HANDLES = Object.freeze(["therealyingtong", "robin_linus", "liameagen", "lucidLuckyLee"]);

// The contacts of a wallet's saved X contacts (`xContactBook`), from the
// `contacts` it keeps (an array, or null for none kept): `[{ handle, name?
// }]` with `handle` in the case it was saved in, read as `[{ handle, shown,
// name }]`, `handle` lowercase, each once, in the order saved. Nothing
// kept yet reads as the starters (`STARTER_X_HANDLES`); a value that is no
// list reads as null. An entry that is no handle is left out.
export function xContacts(saved) {
  const value = saved ?? STARTER_X_HANDLES.map((handle) => ({ handle }));
  if (!Array.isArray(value)) return null;
  const list = [];
  for (const entry of value) {
    const shown = typeof entry?.handle === "string" && HANDLE.test(entry.handle) ? entry.handle : null;
    if (!shown || list.some((c) => c.handle === shown.toLowerCase())) continue;
    list.push({ handle: shown.toLowerCase(), shown, name: typeof entry.name === "string" ? displayName(entry.name) : "" });
  }
  return list;
}

// A wallet's saved X contacts (web/README.md, Saved X contacts), from the
// one value it keeps for them in this browser as read (JSON text, an
// object, or null): `{ contacts, removed, list }`, kept and written whole,
// so a change never lands in part. `contacts` its saved handles
// (`xContacts`); `removed` the handles removed from them and not saved
// since (lowercase, each once, in the order removed), which Send's lists
// leave out even where the wallet tipped them; `list` the id of the tip
// list whose offer to save its handles was taken or dismissed, or null.
// Nothing kept yet reads as the starters, none removed and no list. A
// value that is no such object reads as null, so that a change never
// writes over what could not be read; an entry that is no handle is left
// out.
export function xContactBook(saved) {
  if (saved == null) return { contacts: xContacts(null), removed: [], list: null };
  let value = saved;
  if (typeof value === "string") {
    try { value = JSON.parse(value); } catch { return null; }
  }
  if (!value || typeof value !== "object" || Array.isArray(value) || !Array.isArray(value.contacts)) return null;
  const removed = Array.isArray(value.removed) ? [...new Set(value.removed.map((h) => (typeof h === "string" ? normaliseHandle(h) : null)).filter(Boolean))] : [];
  return { contacts: xContacts(value.contacts), removed, list: typeof value.list === "string" && value.list ? value.list : null };
}

// What is kept for the saved X contacts `book` (`xContactBook`).
export function savedXContactBook(book) {
  return { contacts: savedXContacts(book.contacts), removed: book.removed, list: book.list };
}

// What is kept for the saved X contacts `list` (`xContacts`).
export function savedXContacts(list) {
  return list.map(({ shown, name }) => (name ? { handle: shown, name } : { handle: shown }));
}

// `list` (`xContacts`) with each of `added` (`[{ handle, shown, name }]`)
// not in it put at its end; `list` itself when none is new.
export function withXContacts(list, added) {
  const fresh = [];
  for (const contact of added) {
    const handle = normaliseHandle(contact?.shown ?? contact?.handle);
    if (!handle || list.some((c) => c.handle === handle) || fresh.some((c) => c.handle === handle)) continue;
    const shown = typeof contact.shown === "string" && HANDLE.test(contact.shown) ? contact.shown : handle;
    fresh.push({ handle, shown, name: typeof contact.name === "string" ? displayName(contact.name) : "" });
  }
  return fresh.length ? [...list, ...fresh] : list;
}

// `list` (`xContacts`) without `handle` (any case); `list` itself when it
// has no such handle.
export function withoutXContact(list, handle) {
  const key = String(handle ?? "").toLowerCase();
  return list.some((c) => c.handle === key) ? list.filter((c) => c.handle !== key) : list;
}

// `book` (`xContactBook`) with its contacts changed to `after`
// (`xContacts`) and `list` as its tip list (`book.list` when undefined): a
// handle taken off is marked removed, one saved is not. `book` itself when
// nothing changes.
export function changedXContactBook(book, after, list = book.list) {
  const kept = (handle) => after.some((c) => c.handle === handle);
  const removed = [
    ...book.removed.filter((handle) => !kept(handle)),
    ...book.contacts.map((c) => c.handle).filter((handle) => !kept(handle) && !book.removed.includes(handle)),
  ];
  const same = removed.length === book.removed.length && removed.every((h, i) => h === book.removed[i]);
  return same && after === book.contacts && list === book.list ? book : { contacts: after, removed, list };
}

// The handles this wallet has tipped, newest first, each once (lowercase):
// from Activity's transfers as `markTips` marks them, then any other with a
// saved profile, newest saved first.
export function tippedHandles(transfers, profiles = {}) {
  const handles = [];
  for (const tx of Array.isArray(transfers) ? transfers : []) {
    const handle = tx?.tip?.handle;
    if (typeof handle === "string" && HANDLE.test(handle)) handles.push(handle.toLowerCase());
  }
  const saved = Object.entries(profiles).sort(([, a], [, b]) => b.at - a.at).map(([key]) => key);
  return [...new Set([...handles, ...saved])];
}

// What the Tip on X field suggests for `typed`, the field's text as typed
// or pasted: `rows`, the tipped handles (`tippedHandles`) starting with it
// (its one leading `@` and the space around it aside), any case, at most
// `limit`, each `{ handle, shown, name, picture }` (`shown` in X's case
// where a profile is saved, `picture` whether it has one); and `typed`, the
// handle the text is (`normaliseHandle`, read once), which the field's
// Check checks, or null. Nothing here is asked of any server.
export function tipSuggestions(handles, profiles, typed, limit = 5) {
  const raw = String(typed ?? "").trim();
  const prefix = (raw.startsWith("@") ? raw.slice(1) : raw).toLowerCase();
  const rows = (prefix && !/^[A-Za-z0-9_]*$/.test(prefix) ? [] : handles)
    .filter((h) => h.startsWith(prefix))
    .slice(0, limit)
    .map((h) => {
      const p = savedProfile(profiles, h);
      return { handle: h, shown: p?.handle ?? h, name: p?.name ?? "", picture: !!p?.picture };
    });
  return { rows, typed: normaliseHandle(typed) };
}
