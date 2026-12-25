// The sign-in a bridge's gate may ask for before it gives withdrawal tokens
// (`gate.signin`; web/README.md, Withdraw; API.md, Sign-in): what the unlock
// step keeps while the user is away at X or GitHub, how the sign-in comes
// back, and the words for each outcome. withdraw-unlock.jsx draws it and
// main.jsx connects it to the wallet.
//
// The sign-in service returns to the app with a fragment,
// `#withdraw=pass&provider=x&pass=<hex>`, the pass good for ten minutes and
// only for the wallet whose code it was asked with. The pass is held in
// memory until the bridge has answered: never stored, shown or logged.

import { isPostAddress } from "./withdraw.js";

export const PROVIDER_NAMES = { x: "X", github: "GitHub" };
const providerName = (provider) => PROVIDER_NAMES[provider] ?? "account";

export const WITHDRAW_OUTCOMES = ["pass", "wait", "young", "inactive", "unknown", "denied", "failed", "expired"];
// The fragment keys a return uses, taken out of the address bar once read.
export const WITHDRAW_FRAGMENT_KEYS = ["withdraw", "provider", "pass", "at"];

// A pass is a 64-byte signature and at most 4096 bytes of body, in hex.
const isPass = (text) => typeof text === "string" && text.length > 128 && text.length <= 2 * (64 + 4096) && text.length % 2 === 0 && /^[0-9a-f]+$/i.test(text);

// How a sign-in came back, from the fragment: `{ outcome, provider, pass,
// at }`, `provider` null when it is not named, `pass` for "pass" alone and
// `at` (Unix seconds) for "wait" alone; null when the fragment is no
// return. One that does not read is "failed".
export function withdrawReturn(hash) {
  const params = new URLSearchParams(String(hash ?? "").replace(/^#/, ""));
  const said = params.get("withdraw");
  if (said === null) return null;
  const provider = Object.hasOwn(PROVIDER_NAMES, params.get("provider") ?? "") ? params.get("provider") : null;
  const back = { outcome: WITHDRAW_OUTCOMES.includes(said) ? said : "failed", provider, pass: null, at: null };
  if (back.outcome === "pass") {
    if (!provider || !isPass(params.get("pass"))) return { ...back, outcome: "failed" };
    return { ...back, pass: params.get("pass") };
  }
  if (back.outcome === "wait") {
    const at = Number(params.get("at"));
    if (!Number.isSafeInteger(at) || at <= 0 || at > 8.64e12) return { ...back, outcome: "failed" };
    return { ...back, at };
  }
  return back;
}

// Whether tokens for an account of `provider` need the post too.
export const needsPost = (gate, provider) => !gate.signin || (gate.signin.post === true && provider === "x");

// The mark of a sign-in under way, `{ view, provider, post, payment, at }`:
// the wallet it was begun for (its view token, public values), the post's
// address where one was made, the waiting withdrawal it is for, if any, and
// when. In `sessionStorage` it is this tab's own, whose return is used at
// once, for that wallet alone. A phone often brings the return back in
// another tab, so the same mark is left in `localStorage`: a return that
// finds only that one is used once the user says so. Neither holds a pass.
export const WITHDRAW_SIGN_IN_KEY = "glass_withdrawal_sign_in";
export const WITHDRAW_SIGN_IN_MS = 30 * 60 * 1000;
const AHEAD_MS = 60 * 1000;

const readMark = (storage, now) => {
  try {
    const mark = JSON.parse(storage.getItem(WITHDRAW_SIGN_IN_KEY));
    if (!mark?.view || !Object.hasOwn(PROVIDER_NAMES, mark.provider) || !Number.isFinite(mark.at)) return null;
    if (mark.at > now + AHEAD_MS || now - mark.at > WITHDRAW_SIGN_IN_MS) return null;
    return { view: mark.view, provider: mark.provider, post: typeof mark.post === "string" ? mark.post : null, payment: mark.payment ?? null };
  } catch {
    return null;
  }
};
const drop = (storage) => { try { storage.removeItem(WITHDRAW_SIGN_IN_KEY); } catch {} };

// Leave for the sign-in with `provider`: the post first, where the gate
// wants one, then the marks, then `go(url)`. `url()` asks the wallet for
// the address; `keep(post)` keeps the post for a later sign-in, after a
// wait say. Refuses, going nowhere, without a post that is needed.
export async function beginWithdrawSignIn({ gate, provider, post, view, payment = null, url, keep, session, local, now = Date.now(), go }) {
  const wanted = needsPost(gate, provider);
  const address = wanted ? String(post ?? "").trim() : null;
  if (wanted && !isPostAddress(address)) throw new Error("Paste the link to your post on X first");
  const to = await url();
  if (!/^https?:\/\//.test(to ?? "")) throw new Error("The bridge names no usable sign-in address");
  if (address) await keep?.(address);
  const mark = JSON.stringify({ view, provider, post: address, payment: payment == null ? null : String(payment), at: now });
  for (const storage of [session, local]) {
    try { storage.setItem(WITHDRAW_SIGN_IN_KEY, mark); } catch {}
  }
  go(to);
}

// A load's sign-in return with the mark it answers, `{ returned, mark,
// here }`, or null: `here` says this tab began it. A mark for another
// provider is not this return's. The marks stay until the return is taken
// up (`forgetWithdrawSignIn`), so a load that has to load again finds them;
// a load that is no return drops this tab's, whose sign-in was abandoned.
export function readWithdrawReturn({ hash, session, local, now = Date.now() }) {
  const returned = withdrawReturn(hash);
  if (!returned) {
    drop(session);
    return null;
  }
  const answers = (mark) => (mark && (!returned.provider || returned.provider === mark.provider) ? mark : null);
  const own = answers(readMark(session, now));
  return { returned, mark: own ?? answers(readMark(local, now)), here: !!own };
}

export function forgetWithdrawSignIn({ session, local }) {
  drop(session);
  drop(local);
}

// What the unlock step opens with after a return, for the wallet open now
// (`mine(view)`: whether that is it): `{ provider, pass, post, payment,
// auto, message }`. The pass is kept only for the wallet the sign-in was
// begun for, and used without asking (`auto`) only in the tab that began it.
export function signedInBack({ returned, mark, here }, mine, when) {
  const back = { provider: returned.provider ?? mark?.provider ?? null, pass: null, post: null, payment: null, auto: false, message: "" };
  if (!mark) {
    return returned.outcome === "pass"
      ? { ...back, message: "That sign-in was not started from this wallet in this browser, so it was not used. Sign in again." }
      : { ...back, message: outcomeMessage(returned, when) };
  }
  if (!mine(mark.view)) return { ...back, message: "That sign-in was started from another wallet, so it was not used here. Sign in again to unlock withdrawals for this one." };
  const kept = { ...back, post: mark.post, payment: mark.payment };
  if (returned.outcome !== "pass") return { ...kept, message: outcomeMessage(returned, when) };
  return { ...kept, pass: returned.pass, auto: here };
}

const localTime = (at) => new Date(at * 1000).toLocaleString(undefined, { dateStyle: "long", timeStyle: "short" });

// What a sign-in that gave no pass says.
export function outcomeMessage({ outcome, provider, at }, when = localTime) {
  const name = providerName(provider);
  switch (outcome) {
    case "wait": return `You can withdraw from ${when(at)}. Sign in again with the same ${name === "account" ? name : `${name} account`} then.`;
    case "young": return `This ${name === "account" ? name : `${name} account`} was made too recently to withdraw.`;
    case "inactive": return `This ${name === "account" ? name : `${name} account`} does not have enough activity to withdraw.`;
    case "unknown": return "This GitHub account did not take part in the earlier faucet campaign, so it cannot withdraw.";
    case "denied": return `${name === "account" ? "The provider" : name} did not sign you in. Try again to unlock withdrawals.`;
    case "expired": return "That sign-in expired or was used already. Sign in again.";
    default: return "The sign-in did not go through. Try again in a moment.";
  }
}

// What the bridge's refusal of an account or pass says, by its word
// (`accountRefusal` on the wallet's error), or null for any other failure:
// `{ message, keep, over }`, `keep` when the same pass can be tried again
// (with another post), `over` when signing in again changes nothing.
export function accountRefusal(error) {
  switch (error?.accountRefusal) {
    case "account_held": return { message: "This account is held for review. Try again later by signing in again.", keep: false, over: false };
    case "account_rejected": return { message: "This account was reviewed and cannot withdraw.", keep: false, over: true };
    case "author_mismatch": return { message: "That post is not by the X account you signed in with. Paste that account's own post, or sign in with the account that made this one.", keep: true, over: false };
    case "pass_expired": return { message: "That sign-in has expired. Sign in again.", keep: false, over: false };
    case "pass_required": return { message: "Sign in to unlock withdrawals.", keep: false, over: false };
    case "pass_invalid":
    case "pass_malformed": return { message: "The bridge did not take that sign-in. Sign in again.", keep: false, over: false };
    default: return null;
  }
}

// Whether every token this wallet's account earned at a gate with sign-in
// is used: no other post or sign-in gives this wallet more. With `lightning`
// the step is for a Lightning payment, which a token whose payment came back
// can still make.
export const accountUsedUp = (tokens, owner, gate, { lightning = false } = {}) => !!gate?.signin && tokens.all(owner, gate).length > 0 && tokens.left(owner, gate, { lightning }) === 0;

// Whether what is left for this wallet at a gate is for Lightning alone.
export const lightningOnly = (tokens, owner, gate) => !!gate && tokens.left(owner, gate) === 0 && tokens.left(owner, gate, { lightning: true }) > 0;

// `onlyLightning` is what `lightningOnly` says, for a Bitcoin withdrawal.
export const usedUpMessage = (gate, onlyLightning = false) => (onlyLightning ? (gate?.tokens === 1 ? "This withdrawal can now be made only over Lightning" : "The withdrawals left can be made only over Lightning")
  : !gate?.signin ? "This post's withdrawals are used up"
  : gate.tokens === 1 ? "This account has made its withdrawal" : "This account's withdrawals are used up");

// The accounts the sign-in service takes, from its `/status`: `{ providers,
// waitDays }`. X alone where it does not answer, or names none known here.
export async function offeredProviders(issuer, { fetch = globalThis.fetch, timeout = 10_000 } = {}) {
  try {
    const response = await fetch(`${String(issuer).replace(/\/+$/, "")}/status`, { signal: AbortSignal.timeout(timeout), credentials: "omit" });
    const offered = response.ok ? (await response.json())?.withdrawals : null;
    const providers = [...new Set(offered?.providers ?? [])].filter((p) => Object.hasOwn(PROVIDER_NAMES, p));
    if (providers.length) return { providers, waitDays: Number.isSafeInteger(offered.wait_days) && offered.wait_days > 0 ? offered.wait_days : 0 };
  } catch {}
  return { providers: ["x"], waitDays: 0 };
}
