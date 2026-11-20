// Tipping X handles (web/README.md, Tips): what Send, Activity and the claim
// read and say, kept apart from the screens so it can be tested on its own.
// The wallet (client-wallet.js, `names`) does the tipping, registering and
// claiming through the network's names service; main.jsx draws it.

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
  try {
    const url = new URL(String(value ?? "").trim(), base);
    const tip = new URLSearchParams(url.hash.slice(1)).get("tip");
    if (tip === null) return null;
    return normaliseHandle(tip);
  } catch {
    return null;
  }
}

// The link that opens Send with a tip to `handle` filled in.
export function tipUrl(page, handle) {
  return `${page}#tip=@${handle}`;
}

// Whether a fragment is the claim link, `/#claim`.
export function isClaimLink(hash) {
  return new URLSearchParams(String(hash ?? "").replace(/^#/, "")).has("claim");
}

// How the names service's X sign-in came back, from the fragment it returns
// to the app with: `{ outcome, code, handle }`, `outcome` `signed_in` (with
// the one-time `code` and the account's `handle`), `denied`, `expired` or
// `failed`; null when the fragment is not one. Anything that does not read
// as a sign-in is `failed`.
export const SIGN_IN_OUTCOMES = ["signed_in", "denied", "expired", "failed"];
export function signInReturn(hash) {
  const params = new URLSearchParams(String(hash ?? "").replace(/^#/, ""));
  const outcome = params.get("names");
  if (outcome === null) return null;
  if (outcome === "signed_in") {
    const code = params.get("code");
    const handle = normaliseHandle(params.get("handle") ?? "");
    if (!code || !/^[A-Za-z0-9_-]{8,64}$/.test(code) || !handle) return { outcome: "failed", code: null, handle: null };
    return { outcome, code, handle };
  }
  return { outcome: SIGN_IN_OUTCOMES.includes(outcome) ? outcome : "failed", code: null, handle: null };
}

// The fragment keys the tips' links and the sign-in's return use, which the
// app takes out of the address bar once it has read them.
export const FRAGMENT_KEYS = ["tip", "claim", "names", "code", "handle"];

// What a sign-in that did not finish says; the claim offers it again.
export function signInMessage(outcome) {
  switch (outcome) {
    case "denied": return "X did not sign you in. Try again to claim your tips.";
    case "expired": return "That sign-in expired or was used already. Sign in again.";
    // Begun for a wallet that is not the one open now (another was
    // installed meanwhile): nothing was linked.
    case "other_wallet": return "That X sign-in was started from another wallet, so nothing was linked to this one. Sign in again to link your handle here.";
    default: return "The X sign-in did not go through. Try again in a moment.";
  }
}

// A names-service failure (its `namesCode`, client-wallet.js), in the words
// the app shows; `handle` is the one it was about.
export function namesErrorMessage(error, handle = "") {
  const who = handle ? `@${handle}` : "This handle";
  // Refused before anything was asked: begun for a wallet not installed now.
  if (error?.walletReplaced) return WALLET_CHANGED;
  switch (error?.namesCode) {
    case "unreachable": return "The tip service cannot be reached. Try again in a moment.";
    case "handle": return "Not an X handle: 1 to 15 letters, digits or _";
    case "exhausted": return `${who} can't take tips right now: their wallet has no address left at the tip service. Try again later.`;
    case "key_changed": return `${who}'s wallet changed since you last tipped them. Check with them before paying the new one.`;
    case "bad_bundle": return `The tip service's answer for ${who} does not check out. Nothing was sent.`;
    case "not_registered": return `${who} has not linked a wallet.`;
    case "key": return `${who} is linked to another wallet now.`;
    case "code": return "That sign-in expired or was used already. Sign in again.";
    case "expired": return "That tip expired: its sender's wallet takes it back.";
    case "taken_back": return "Its sender took that tip back.";
    case "claimed": return "That tip was claimed already.";
    case "full": return `The tip service holds too many tips for ${who}. Try again later.`;
    case "no_tip": return `No tip of yours is waiting for ${who}.`;
    case "route_changed": return `${who}'s tip route changed. Nothing was sent. Check where it goes now, then slide again.`;
    case "landing": return `Your tip to ${who} has not landed yet. Nothing was taken back: try again once it has.`;
    case "escrows_full": return "This wallet holds too many tips waiting in escrow. Take some back, or wait for them to be claimed or expire.";
    case "malformed": case "refused": case "signature":
      return "The tip service refused. Try again in a moment.";
    default: return String(error?.message || error || "The tip service failed");
  }
}

// What a step begun for one wallet says once another is installed (the
// names calls' `walletReplaced` refusal, client-wallet.js).
export const WALLET_CHANGED = "The wallet changed since this began, so nothing was done. Check the wallet shown and try again.";

// The words for a handle that has no wallet yet, on Send's pad.
export function escrowNotice(handle) {
  return `@${handle} has no wallet yet. They can claim this by signing in with X. Until they do, you can take it back, and this network's tip service holds it.`;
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
    case "landing": return "On its way to the tip service";
    case "waiting": return `Waiting for @${tip.handle} to claim`;
    // Its escrow's key spent by a sweep this wallet did not sign: the
    // handle's claim, or another copy of this wallet taking it back.
    case "spent": return "Claimed or taken back";
    case "taken_back": return "Taken back";
    case "refunded": return "Refunded (expired)";
    default: return "";
  }
}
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
    const tip = escrowed ? { handle: escrowed.handle, status: escrowed.status, expires_at: escrowed.expires_at ?? null, escrow: escrowed.escrow }
      : tx.tipHandle ? { handle: tx.tipHandle } : null;
    if (!tip) return tx;
    changed = true;
    return { ...tx, tip };
  });
  return changed ? marked : transfers;
}

// How often Activity's refresh asks the names service about tips, at most
// (the tips sent, and the payouts to collect for the linked handle and the
// handles linked before, `payoutHandles`), and how often a linked name's
// bundles are looked at.
export const TIP_CHECK_MS = 20 * 1000;
export const TOP_UP_MS = 5 * 60 * 1000;
// How often, at most, a refresh collects again while a payout collected is
// still arriving (its coin pending its sigil): its landing is then told to
// the service within seconds, not a TIP_CHECK_MS later.
export const PAYOUT_CHECK_MS = 5 * 1000;
// Top up once fewer than this share of the service's maximum are unused.
export function topUpLow(maxBundles) {
  return Math.max(1, Math.ceil(Number(maxBundles || 0) / 4));
}

// The handles whose payouts Activity's sync collects (`collect_payouts`):
// the one linked to this wallet, and each one linked to it before (`owed`),
// whose payouts the service lists this wallet's key until it has them all,
// whoever the handle names now. Each once, the linked one first.
export function payoutHandles(linked, owed) {
  const handles = [linked, ...(Array.isArray(owed) ? owed : [])].filter((h) => typeof h === "string" && h);
  return [...new Set(handles)];
}

// The tip handles a wallet keeps in this browser, `{ link, owed }`: the
// handle linked to it (`link`, or null) and the handles its name key may
// still be owed payouts under (`owed`), from the two saved values as read
// (JSON text, or null when unset). Anything that does not read as a handle
// is left out.
export function tipHandles(savedLink, savedOwed) {
  const read = (text, fallback) => {
    try { return JSON.parse(text) ?? fallback; } catch { return fallback; }
  };
  const link = read(savedLink, null);
  const owed = read(savedOwed, []);
  return {
    link: typeof link === "string" && HANDLE.test(link) ? link : null,
    owed: Array.isArray(owed) ? [...new Set(owed.filter((h) => typeof h === "string" && HANDLE.test(h)))] : [],
  };
}

// Every change to `{ link, owed }` is one of the four below, applied to the
// pair as saved at the moment it is written (main.jsx, `updateTipHandles`).
// Each returns the pair it was given when it changes nothing, and only
// `settled` ever takes a handle out of both: a handle the wallet may be
// owed payouts under stays in one or the other until the service says
// nothing is left there.

// `handle` linked, as a claim's registration binds it to this wallet's key:
// the handle linked before, if another, becomes owed.
export function linkedTo(handles, handle) {
  if (handles.link === handle) return handles;
  const owed = handles.link && !handles.owed.includes(handles.link) ? [...handles.owed, handles.link] : handles.owed;
  return { link: handle, owed };
}

// `handle` linked no more, as the service says when another wallet holds it
// (`key`, `not_registered`): it becomes owed, since its claims' payouts may
// still be listed to this wallet. Nothing changes when the link is another
// handle by now.
export function unlinked(handles, handle) {
  if (handles.link !== handle) return handles;
  return { link: null, owed: handles.owed.includes(handle) ? handles.owed : [...handles.owed, handle] };
}

// `handle` collected on, before a claim is made for it again: kept as owed
// unless it is the linked one.
export function collecting(handles, handle) {
  if (handles.link === handle || handles.owed.includes(handle)) return handles;
  return { link: handles.link, owed: [...handles.owed, handle] };
}

// `handle` settled: the service owes this wallet's key nothing there
// (`releases`), so it is no longer collected, unless it is linked.
export function settled(handles, handle) {
  if (handles.link === handle || !handles.owed.includes(handle)) return handles;
  return { link: handles.link, owed: handles.owed.filter((h) => h !== handle) };
}

// Whether collecting a handle failed with the service's word that this
// wallet's key is owed nothing there (`key`, `not_registered`): it lists the
// key no payout under a handle bound to another key, and the key, no longer
// bound, can claim nothing new there. Any other failure says nothing.
export function releases(error) {
  return error?.namesCode === "key" || error?.namesCode === "not_registered";
}

// The question a wallet restored here is asked once, where the network has
// a names service: which X handle, if any, it linked. Kept in the wallet's
// browser metadata (`RESTORE_KEY`), written by the restore
// (client-wallet.js) and changed in one way only (main.jsx,
// `updateRestore`), on the value as saved then. A question is `{ state,
// handle?, install }`, `state` one of:
//
// - `"ask"` (`RESTORE_ASKED`): not answered yet, asked again after a reload;
// - `"none"` (`RESTORE_NONE`): answered "I didn't link one", and nothing is
//   asked of the service on its own for this wallet;
// - `"owed"` (`RESTORE_OWED`), with `handle`: a handle entered, its
//   recovery owed: the sync takes up the addresses the wallet's uploads
//   named (`recover`, by the wallet's name key) and collects every payout
//   the service keeps for that key under any handle (`collectOwed`) until
//   both succeed, then asks the service whether the key holds `handle`, and
//   only then saves the handle, with the handles of payouts still arriving
//   (`restoredHandles`), and drops the question;
//
// or none: never asked (a wallet created here), or done. `install` is the
// install marker of the restore that asked it (client-wallet.js,
// `INSTALL_KEY`: written afresh by every install), kept with its answer, so
// an answer settles only the question of the same restore, and stands only
// while the wallet that restore installed is the one installed
// (`restoreShown`).
export const RESTORE_KEY = "glass_x_restore";
export const RESTORE_ASKED = "ask";
export const RESTORE_NONE = "none";
export const RESTORE_OWED = "owed";

// The question a restore under install marker `install` asks.
export function restoreAsked(install) {
  return { state: RESTORE_ASKED, install: typeof install === "string" ? install : null };
}

// The question as saved (JSON text, or null when unset): one of the values
// above, or null for anything else.
export function restoreQuestion(saved) {
  let value;
  try { value = JSON.parse(saved); } catch { return null; }
  if (!value || typeof value !== "object") return null;
  const install = typeof value.install === "string" ? value.install : value.install === null ? null : undefined;
  if (install === undefined) return null;
  if (value.state === RESTORE_ASKED || value.state === RESTORE_NONE) return { state: value.state, install };
  const handle = value.state === RESTORE_OWED ? normaliseHandle(value.handle) : null;
  return handle && handle === value.handle ? { state: RESTORE_OWED, handle, install } : null;
}

// The text a question is saved as (`restoreQuestion` reads it back).
export function restoreSaved(question) {
  return JSON.stringify(question.state === RESTORE_OWED ? { state: RESTORE_OWED, handle: question.handle, install: question.install } : { state: question.state, install: question.install });
}

// Whether `question` is open: asked and not answered yet.
export function restoreOpen(question) {
  return question?.state === RESTORE_ASKED;
}

// The question that stands for the wallet session, of the one `saved` and
// the one this page holds unsaved (`held`, a restore's question it could not
// save, client-wallet.js `heldAsk`), under `install`, the install marker of
// the wallet installed for that session (client-wallet.js, `names.install`).
// The held one is the newest restore's: it stands unless what is saved is
// that same restore's question (the same install marker), saved or answered
// since. With none held, what is saved stands only under the install marker
// of the wallet installed now: an answer saved by an earlier restore, the
// wallet since installed again (another tab's restore, whose question that
// tab alone may hold), stands for nothing. An answer saved by an earlier
// restore never settles a later one's question, and a question under no
// marker is no restore's.
export function restoreShown(saved, held, install) {
  const current = held ? held.install : install;
  if (saved && typeof current === "string" && saved.install === current) return saved;
  return held ?? null;
}

// The question answered with `handle` (null: none was linked), under the
// same restore. Only an open question is answered: one answered already,
// in another tab say, is left as it is.
export function restoreAnswered(question, handle) {
  if (!restoreOpen(question)) return question;
  return handle ? { state: RESTORE_OWED, handle, install: question.install } : { state: RESTORE_NONE, install: question.install };
}

// The handle whose recovery is owed, or null.
export function restoreOwed(question) {
  return question?.state === RESTORE_OWED ? question.handle : null;
}

// The question once the recovery owed for `handle` is done: gone. Left as
// it is when it is no longer that one.
export function restoreDone(question, handle) {
  return restoreOwed(question) === handle ? null : question;
}

// The tip handles once a restored wallet's typed `handle` is taken up,
// decided on the pair as saved when it is written: linked where the service
// says this wallet's key holds it (`bound`) and no handle is linked by then,
// as a claim's registration links one; otherwise collected on as owed, as a
// handle linked before is, until the service says the key is owed nothing
// there (`settled`). A handle linked meanwhile (Link X handle, here or in
// another tab) is the user's later choice and stays linked: the typed one is
// then only owed. The typed handle is never linked on the user's word.
// `payouts`, what collecting by the wallet's key alone found
// (`collectOwed`), adds the handle of each payout not settled yet (not
// credited, or credited without the service confirming it was told,
// `acknowledged`) to the owed list, so the sync goes on collecting there
// until the service has let it go.
export function restoredHandles(handles, handle, bound, payouts = []) {
  const link = bound && (handles.link === null || handles.link === handle);
  let after = link ? linkedTo(handles, handle) : collecting(handles, handle);
  for (const payout of Array.isArray(payouts) ? payouts : []) {
    if (!payoutSettled(payout) && typeof payout?.handle === "string" && HANDLE.test(payout.handle)) after = collecting(after, payout.handle);
  }
  return after;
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

// The words for a restore's answer this browser could not save, which the
// question then shows with Not now (it is asked again after a reload); and
// for a question it could not save at all, which it shows until storage
// takes it.
export const RESTORE_SAVE_FAILED = "This browser could not save your answer. Free some browser storage, then try again.";
export const RESTORE_UNSAVED = "This browser could not save this question, so it is not asked again after you leave. Free some browser storage.";

// The words for a typed handle the service does not bind to this wallet's
// key.
export function notLinkedMessage(handle) {
  return `@${handle} is not linked to this wallet. Sign in with X to link it.`;
}

// The claim, as states the claim screen shows. `names` is the wallet's side
// (`register(code, replace)`, `keep(handle, link)`, `topUp(handle)`,
// `waitingTips(handle)`, `claimTips(handle)`), each a promise; `keep` saves
// the handle with the wallet before anything is claimed for it (`linkedTo`
// when `link`, else `collecting`), and fails when it cannot. `onState`
// hears every state as it is entered, the last one also returned:
//
// - `{ step: "linking", handle }` while the sign-in's code is registered;
// - `{ step: "bound", handle, code }`: the X account is bound to another
//   wallet, and the user is asked before `replace` is set;
// - `{ step: "claiming", handle }` while tips are listed and claimed;
// - `{ step: "claimed", handle, rows }`, the outcome (`claimRows`);
// - `{ step: "failed", outcome, message }` for a sign-in to make again;
// - `{ step: "error", handle, message, retry }`, `retry` what to run again
//   (`{ code, replace }` before the account is linked, `{ claim, link }`
//   when the link it made could not be saved, else `{ claim }`);
// - `{ step: "changed", handle, message }` when a step was refused because
//   the wallet it was begun for is not the one installed now
//   (`walletReplaced`): nothing was done there, and nothing is retried.
export async function linkAndClaim(names, { code, handle, replace = false }, onState = () => {}) {
  const enter = (state) => (onState(state), state);
  enter({ step: "linking", handle });
  let registration;
  try {
    registration = await names.register(code, replace);
  } catch (error) {
    if (error?.walletReplaced) return enter(changed(handle));
    if (error?.namesCode === "bound" && !replace) return enter({ step: "bound", handle, code });
    if (error?.namesCode === "code") return enter({ step: "failed", outcome: "expired", message: signInMessage("expired") });
    return enter({ step: "error", handle, message: namesErrorMessage(error, handle), retry: { code, replace } });
  }
  // The handle as X spells it, read as any handle is: anything else the
  // service answers is not shown or saved.
  const linked = normaliseHandle(registration?.account?.handle) ?? handle;
  return claim(names, linked, onState, { linked: true, link: true });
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
// is linked to. The handle is saved with the wallet first (`keep`; linked
// when `link`, as right after its registration): a payout claimed is
// collected only for a handle saved here, so when the save fails nothing is
// claimed. Its bundles are then topped up, best effort.
export async function claim(names, handle, onState = () => {}, { linked = false, link = false } = {}) {
  const enter = (state) => (onState(state), state);
  enter({ step: "claiming", handle, linked });
  try {
    await names.keep(handle, link);
  } catch (error) {
    // Storage is not to blame when the wallet changed: say that instead.
    if (error?.walletReplaced) return enter(changed(handle));
    return enter({ step: "error", handle, linked, message: keepFailedMessage(handle), retry: { claim: true, link } });
  }
  await Promise.resolve(names.topUp(handle)).catch(() => {});
  let waiting;
  try {
    waiting = await names.waitingTips(handle);
  } catch (error) {
    if (error?.walletReplaced) return enter(changed(handle));
    return enter({ step: "error", handle, linked, message: namesErrorMessage(error, handle), retry: { claim: true } });
  }
  let claims = { attempts: [], payouts: [] };
  // A claim also collects the payouts of earlier claims (`claim_tips`).
  if (waiting.some((t) => t.state === "waiting" || t.payout)) {
    try {
      claims = await names.claimTips(handle);
    } catch (error) {
      if (error?.walletReplaced) return enter(changed(handle));
      return enter({ step: "error", handle, linked, message: namesErrorMessage(error, handle), retry: { claim: true } });
    }
  }
  return enter({ step: "claimed", handle, linked, rows: claimRows(waiting, claims) });
}

// A claim's rows: one per tip, for every escrow the service listed for the
// handle and every one the claim (`claims`, `claim_tips`: `{ attempts,
// payouts }`, read from a listing of its own) claimed or collected, a tip
// arriving between the two included. Many tips from one sender are a row
// each: every tip is an escrow of its own. A row is `{ escrow, amount,
// state, coin?, message? }`: `coin` the payout's coin (hex) once a claim's
// answer or a listing named it, `message` why a `failed` row was not
// claimed. Its state moves only by `claimRowAfter`, on these events:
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
  const plain = ({ message, ...rest }) => rest;
  switch (event.type) {
    case "claiming":
      return open ? plain({ ...row, state: "claiming" }) : row;
    case "claimed": {
      if (!open) return row;
      const attempt = event.attempt;
      if (attempt.claimed !== null && attempt.claimed !== undefined) return plain({ ...row, ...coin(attempt.coin), amount: Number(attempt.claimed), state: "arriving" });
      if (CLOSED.includes(attempt.namesCode)) return plain({ ...row, amount: null, state: attempt.namesCode });
      return { ...row, state: "failed", message: attempt.namesCode ? namesErrorMessage({ namesCode: attempt.namesCode }) : attempt.error || "Not claimed" };
    }
    case "unclaimed":
      return row.state === "listed" || row.state === "claiming" ? { ...row, state: "failed", message: "Not claimed: try again" } : row;
    case "payout": {
      const payout = event.payout;
      const state = payout.state === "credited" ? "confirmed" : "arriving";
      return plain({ ...row, ...coin(payout.coin), amount: Number(payout.amount ?? row.amount), state });
    }
    case "received":
      return plain({ ...row, state: "confirmed" });
    default:
      return row;
  }
}

export function claimRows(waiting, { attempts = [], payouts = [] } = {}) {
  const listed = new Map(waiting.map((tip) => [tip.escrow, tip]));
  const escrows = [...new Set([...listed.keys(), ...attempts.map((a) => a.escrow), ...payouts.map((p) => p.escrow)])];
  return escrows.map((escrow) => {
    const tip = listed.get(escrow);
    const attempt = attempts.find((a) => a.escrow === escrow);
    const payout = payouts.find((p) => p.escrow === escrow);
    let row = { escrow, amount: Number(attempt?.amount ?? tip?.amount ?? payout?.amount), state: "listed" };
    // As the service listed it: waiting, claimed by this wallet before with
    // its payout kept for it until it is in, or closed.
    if (tip?.payout) row = claimRowAfter(row, { type: "payout", payout: { ...tip.payout, state: "arriving" } });
    else if (tip && tip.state !== "waiting") row = { ...row, amount: null, state: tip.state };
    // The claim's own collection, then its claims.
    if (payout) row = claimRowAfter(row, { type: "payout", payout });
    if (attempt) row = claimRowAfter(claimRowAfter(row, { type: "claiming" }), { type: "claimed", attempt });
    return claimRowAfter(row, { type: "unclaimed" });
  });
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
// row); and when none was waiting, says so.
export function claimSummary(handle, rows, format = String) {
  const coming = rows.filter((r) => r.state === "arriving" || r.state === "confirmed");
  if (!coming.length) {
    return rows.length ? `No tips are waiting for @${handle} now` : `No tips are waiting for @${handle}`;
  }
  const total = coming.reduce((sum, r) => sum + r.amount, 0);
  const arrived = coming.every((r) => r.state === "confirmed");
  return `${coming.length} tip${coming.length === 1 ? "" : "s"}, ${format(total)}, ${arrived ? "arrived" : "arriving"}`;
}

// Whether a claim has brought anything into the balance: the time to ask
// for a backup.
export function claimLanded(rows) {
  return rows.some((r) => r.state === "confirmed");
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
// lookup, or one saved from either), for showing: control characters and
// the invisible and direction-changing ones dropped, as the service and the
// wallet drop them (glass_wallet::names::display_name), so a name cannot
// reorder or hide what is shown beside it; at most NAME_CHARS characters.
const HIDDEN = /[\p{Cc}\u200b-\u200f\u202a-\u202e\u2066-\u2069\ufeff]/gu;
export function displayName(name) {
  return Array.from(String(name ?? "").replace(HIDDEN, "")).slice(0, NAME_CHARS).join("");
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

// The words for a handle X says does not exist, and for one that could not
// be checked.
export function noXAccount(handle) {
  return `No X account called @${handle}`;
}
export const PROFILE_UNCHECKED = "Couldn't check this handle on X";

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
// handle the text is (`normaliseHandle`, read once), for the last row,
// "Tip @<typed>", or null. Nothing here is asked of any server.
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
