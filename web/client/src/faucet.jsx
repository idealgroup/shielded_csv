// The faucet is a contact: Request lists it among the contacts while it has
// something to pay, and asking it is an ask like any other, kept as an
// Asked Faucet row in Activity until its payment shows there (main.jsx
// keeps the row). This file is what the faucet offers this browser, the
// pane a picked Faucet shows, and what a sign-in came back with.
//
// The faucet pays sign-ins during a campaign of a fixed run of days. A
// sign-in pays nothing itself: it gets the wallet a first claim token and
// one for each day left (get-coins.js), and back from it the app fetches
// them and claims the first at once (use-faucet-asks.js). On a later day
// the pane offers Claim today's coins, with no sign-in.
import { useCallback, useEffect, useRef, useState } from "react";
import { PressDepth } from "./components/interior/press-depth";
import { discoverFaucetActions } from "./get-coins.js";
import { STALLED, faucetAskStalled } from "./faucet-asks.js";
import { faucetAskIsUncertain } from "./faucet-attempts.js";
import { FAUCET_PROVIDERS } from "./faucet-providers.js";
import { formatBtc } from "./shell.jsx";

// What the faucet offers: its sign-ins (`providers`), whether the wallet
// server passes welcomes on (`welcome`), what each pays (`amounts`,
// `{ welcome, claim, first }`, null where the faucet did not say), and its
// whole status (`status`), which names its claim tokens' issuer, campaign
// and keys. Checked in the background, and again when the browser comes
// back online or to the tab.
export function useFaucetOffers(faucet, retry) {
  const [providers, setProviders] = useState([]);
  const [welcome, setWelcome] = useState(false);
  const [amounts, setAmounts] = useState({ welcome: null, claim: null, first: null });
  const [status, setStatus] = useState(null);
  const blocked = useRef(false);
  const onUnavailable = useCallback((reason) => {
    if (reason !== "disabled" && reason !== "request") return;
    blocked.current = true;
    setWelcome(false);
  }, []);
  useEffect(() => {
    if (!faucet) return;
    let generation = 0, active = true;
    const check = () => {
      const current = ++generation;
      blocked.current = false;
      const fresh = () => active && current === generation;
      discoverFaucetActions({
        faucet, retry,
        onProviders: value => { if (fresh()) setProviders(value); },
        // Known sign-ins are kept on a transport failure.
        onProvidersError: () => {},
        // A capability check already under way cannot undo a later hard
        // refusal. Only a new check clears that suppression.
        onWelcome: value => { if (fresh()) setWelcome(value && !blocked.current); },
        onAmounts: value => { if (fresh()) setAmounts(value); },
        onFaucet: value => { if (fresh()) setStatus(value); },
      });
    };
    const visible = () => { if (document.visibilityState === "visible") check(); };
    check();
    window.addEventListener("online", check);
    document.addEventListener("visibilitychange", visible);
    return () => { active = false; window.removeEventListener("online", check); document.removeEventListener("visibilitychange", visible); };
  }, [faucet, retry]);
  return { providers, welcome, amounts, status, onUnavailable };
}

// What the claim tokens kept here leave to ask for (`claims`, from
// use-faucet-asks.js): whether today's coins can be claimed with no sign-in,
// and the sign-ins that would get new tokens. Before that is known, every
// sign-in the faucet offers.
const signable = (offers, claims) => claims?.signable ?? offers.providers;

// What the claim on offer pays: more for a sign-in's first.
export const claimAmount = (offers, claims) => (claims?.first ? offers.amounts.first ?? offers.amounts.claim : offers.amounts.claim);

// What a sign-in is paid, in a line.
function signInPays(offers) {
  const { first, claim } = offers.amounts;
  if (first && claim && first !== claim) return `Pays ${formatBtc(first)}, then ${formatBtc(claim)} a day, to each sign-in`;
  return claim ? `Pays ${formatBtc(claim)} a day to each sign-in` : "Pays each sign-in once a day";
}

// Whether there is something to ask the faucet for: a sign-in's daily
// coins, or the welcome of a wallet it has not paid yet.
export function faucetPays({ offers, welcomed, claims }) {
  return Boolean(claims?.claimable) || signable(offers, claims).length > 0 || (offers.welcome && !welcomed);
}

// The line under the Faucet's name among Request's contacts.
export function faucetLine({ offers, welcomed, welcomedAgo, claims }) {
  if (claims?.claimable) return claimAmount(offers, claims) ? `${formatBtc(claimAmount(offers, claims))} to claim today` : "Today's coins to claim";
  if (offers.providers.length && !signable(offers, claims).length && !(offers.welcome && !welcomed)) return claims?.enrolled === false ? "Not taking sign-ins now" : "Claimed today, more tomorrow";
  if (offers.welcome && !welcomed) return offers.amounts.welcome ? `Pays ${formatBtc(offers.amounts.welcome)} to each new wallet` : "Pays each new wallet its first coins";
  if (signable(offers, claims).length) return signInPays(offers);
  return welcomed ? `Welcomed ${welcomedAgo}` : "Nothing to ask for now";
}

// Render again when the next queued ask among `asks` becomes stalled, so
// its wording changes without waiting for some other update.
export function useFaucetStalled(asks) {
  const [, tick] = useState(0);
  const due = asks.filter((entry) => entry.state === "queued" && !faucetAskStalled(entry))
    .map((entry) => Date.parse(entry.created) + STALLED).filter(Number.isFinite);
  const next = due.length ? Math.min(...due) : null;
  useEffect(() => {
    if (next === null) return;
    const timer = setTimeout(() => tick((count) => count + 1), Math.max(0, next - Date.now()) + 50);
    return () => clearTimeout(timer);
  }, [next]);
}

// Retained welcomes and sign-ins have independent status and retry actions.
// A queued ask whose payment has not arrived after a few minutes says so,
// rather than reading as queued indefinitely.
// Admission does not promise payment; queued asks remain explicitly retryable.
// A sign-in's ask also says where it has got to after the sign-in (`step`:
// "claiming" while its tokens are fetched and the first is redeemed).
// `claims` is what the kept tokens leave to ask for.
// There is no button to recover a proof otherwise: a wallet the faucet has not
// paid asks with Ask Faucet, which recovers an earlier payment to it just the
// same, and an ask whose payment does not arrive asks again by itself
// (use-faucet-asks.js, marked `auto`).
export function FaucetPane({ offers, ask, asks = ask ? [ask] : [], askedAgo, welcomed, welcomedAgo, busy, onWelcome, onSignIn, onClaim, claims, notice, coordinationAvailable = true }) {
  const canWelcome = offers.welcome && !welcomed;
  const claimable = Boolean(claims?.claimable);
  const signIns = signable(offers, claims);
  // Every sign-in keeps its button, greyed out when there is nothing to
  // press it for: its coins are claimed for today, or the faucet is not
  // taking sign-ins. One with coins to claim reads Claim instead of Ask.
  const tokens = claims?.tokens ?? (claimable && claims.provider ? { [claims.provider]: claims.first ? "first" : "day" } : {});
  const providers = [...new Set([...offers.providers, ...Object.keys(tokens)])].filter((provider) => FAUCET_PROVIDERS[provider]);
  const signInButtons = providers.map((provider) => {
    const name = FAUCET_PROVIDERS[provider];
    if (tokens[provider]) return { provider, label: `Claim today's ${name} coins`, onClick: () => onClaim(provider) };
    if (signIns.includes(provider)) return { provider, label: `Ask with ${name}`, onClick: () => onSignIn(provider) };
    return { provider, label: claims?.covered?.includes(provider) ? `${name} coins claimed today` : `Ask with ${name}`, off: true };
  });
  // A claim whose sign-in is not known still has its button.
  const namelessClaim = claimable && !Object.keys(tokens).length;
  const canAskWelcome = (welcome) => offers.welcome && (canWelcome || welcome?.recovery || welcome?.interrupted || welcome?.entry.state === "queued");
  useFaucetStalled(asks);
  const states = asks.map((entry) => {
    const recovering = entry.state === "recovering";
    const recovery = entry.recovery || recovering;
    const uncertain = coordinationAvailable && faucetAskIsUncertain(entry, busy);
    const interrupted = entry.state === "interrupted" || (uncertain && !entry.provider);
    const restart = uncertain && entry.provider;
    const ago = typeof askedAgo === "function" ? askedAgo(entry.created) : askedAgo;
    // A sign-in that never came back may still be open elsewhere, so it
    // is not called failed; it is simply asked again, by the same button.
    const line = restart
      ? entry.claim ? "Your claim didn't finish. Claim again to continue."
        : `Your ${FAUCET_PROVIDERS[entry.provider] ?? "sign-in"} sign-in didn't finish. Ask again to continue.`
      : interrupted
        ? entry.note || "Welcome submission may have been interrupted. Retry checks the same request."
        : entry.state === "asked" && entry.step === "claiming"
          ? "Getting coins…"
        : entry.state === "asked"
          ? "Asking the faucet…"
          : faucetAskStalled(entry)
            ? `Asked ${ago}. The payment hasn't arrived yet. ${entry.provider ? "Ask again with its sign-in." : "Retry to ask the faucet again."}`
          : entry.state === "queued"
            ? `Asked ${ago}. Its payment may still arrive. Retry if it does not.`
            : recovering
              ? entry.auto
                ? "The payment had not arrived, so its proof was asked for again. Retry if the coins do not arrive."
                : "Proof recovery requested. Retry if the coins do not arrive."
              : recovery
                ? "Recover the existing payment proof. This does not create another coin."
                : null;
    return { entry, recovery, interrupted, restart, line, waiting: entry.state === "asked" && !uncertain };
  });
  // Only a refusal that came back from the faucet's sign-in (`refused`,
  // set from its callback) is left out: its own tab and Activity say why,
  // and the buttons below already say what can be asked. Every other
  // failure, a claim the faucet could not pay or a sign-in that failed
  // before or without its callback, has no other place, so it stays,
  // under its sign-in's name, like a welcome's refusal.
  const listed = states.filter(({ entry, line }) => !(entry.provider && entry.state === "failed" && entry.refused && !line));
  const welcome = states.find(({ entry }) => !entry.provider);
  const waiting = states.some((state) => state.waiting);
  const amount = asks[0]?.amount ?? (canWelcome ? offers.amounts.welcome
    : claimable ? claimAmount(offers, claims)
    : signIns.length ? offers.amounts.first ?? offers.amounts.claim
    : offers.providers.length ? offers.amounts.claim : null);
  const line = !coordinationAvailable
    ? "This browser cannot coordinate faucet requests across tabs. Use HTTPS and an up-to-date browser."
    : canWelcome
      ? "The faucet pays each new wallet once."
      : claimable
        ? "Today's coins are ready. No sign-in needed."
      : signIns.length
        ? "Sign in to ask: the faucet pays each account once a day while its campaign runs."
      : offers.providers.length && claims && !claims.enrolled
        ? "The faucet is not taking sign-ins now."
      : offers.providers.length
        ? "Today's coins are claimed. Come back tomorrow."
        : welcomed
          ? `Welcomed ${welcomedAgo}, nothing more to ask`
          : "The faucet has nothing to pay right now.";
  return (
    <div className="flex min-h-0 flex-1 flex-col justify-end">
      <div className="flex min-h-0 flex-1 flex-col items-center justify-center gap-2 overflow-y-auto px-3 text-center">
        {amount ? <div className="text-[34px] font-semibold leading-tight tracking-tight tabular-nums">{formatBtc(amount)}</div> : null}
        {notice && (
          <div role={notice.error ? "alert" : "status"} className={`text-[13px] leading-snug ${notice.error ? "text-red-600 dark:text-red-400" : ""}`}>
            <p className="font-semibold">{notice.title}</p>
            {notice.description && <p>{notice.description}</p>}
          </div>
        )}
        {coordinationAvailable && listed.map(({ entry, line }, index) => (
          <div key={entry.attempt ?? entry.request ?? index} className="text-[13px] leading-snug">
            {/* A refusal always says which ask it is about, even alone. */}
            {(listed.length > 1 || entry.state === "failed") && <p className="font-semibold">{entry.provider ? FAUCET_PROVIDERS[entry.provider] ?? entry.provider : "Welcome"}</p>}
            {entry.state === "failed" && <p className="text-red-600 dark:text-red-400">Not queued: {entry.note || "the faucet did not take the ask"}</p>}
            {line && <p>{line}</p>}
          </div>
        ))}
        {(!coordinationAvailable || !listed.some((state) => state.line)) && <p className="text-[13px] leading-snug">{line}</p>}
      </div>
      {coordinationAvailable && !waiting && (
        <div className="flex flex-col gap-2">
          {namelessClaim && (
            <PressDepth onClick={() => onClaim()} disabled={busy} wrapperClassName="w-full" className="h-10! w-full">
              Claim today's coins
            </PressDepth>
          )}
          {signInButtons.map(({ provider, label, onClick, off }) => (
            <PressDepth key={provider} onClick={onClick} disabled={busy || Boolean(off)} wrapperClassName="w-full" className="h-10! w-full">
              {label}
            </PressDepth>
          ))}
          {canAskWelcome(welcome) ? (
            <PressDepth onClick={onWelcome} disabled={busy} wrapperClassName="w-full" className="h-10! w-full">
              {welcome?.recovery ? "Retry recovery" : welcome?.interrupted || welcome?.entry.state === "queued" ? "Retry welcome" : "Ask Faucet"}
            </PressDepth>
          ) : (offers.welcome || welcomed || offers.amounts.welcome) ? (
            <PressDepth disabled wrapperClassName="w-full" className="h-10! w-full">
              {welcomed ? "Welcome coins claimed" : "Ask Faucet"}
            </PressDepth>
          ) : null}
        </div>
      )}
    </div>
  );
}

// What a sign-in ended with, for the ask it was made for: the faucet sends
// the browser back with `?faucet=<outcome>`.
const OUTCOMES = {
  claimed: "This account is already claiming in another wallet. Claim from that wallet, or sign in with a different account",
  full: "Every place in the faucet's campaign is taken",
  later: "Today's places are taken. Try again tomorrow",
  closed: "The faucet is not taking sign-ins now",
  expired: "The sign-in expired",
  denied: "Sign-in cancelled",
  request: "The faucet could not take this wallet's sign-in",
  failed: "The sign-in failed",
};

// The parts of the address a sign-in's return carries.
const CALLBACK = ["faucet", "provider", "before"];
const callbackParams = new URLSearchParams(location.search);

// The cutoff the faucet turned an account away by, as a day in words.
export function tooNew(before) {
  const date = /^\d{4}-\d{2}-\d{2}$/.test(before ?? "") ? new Date(`${before}T00:00:00Z`) : null;
  const day = date && !Number.isNaN(date.getTime())
    ? date.toLocaleDateString("en-GB", { day: "numeric", month: "long", year: "numeric", timeZone: "UTC" }) : null;
  return `This account is too new: the faucet pays accounts made before ${day ?? "its cutoff date"}`;
}

export function readFaucetOutcome(search) {
  const params = new URLSearchParams(search);
  const outcome = params.get("faucet");
  if (!outcome) return null;
  // The sign-in went through, and nothing is paid yet: the ask goes on
  // (`resume`: fetch the tokens of this sign-in and claim the first).
  if (outcome === "issued") return { state: "asked", note: "", step: "claiming", resume: params.get("provider") };
  // The faucet turned the sign-in away (`refused`: the faucet tab and
  // Activity say why, so the pane need not). It takes only accounts made
  // before its cutoff.
  if (outcome === "young") return { state: "failed", note: tooNew(params.get("before")), refused: true };
  return { state: "failed", note: OUTCOMES[outcome] ?? OUTCOMES.failed, refused: true };
}

// Keep the public callback in the URL until the ask update succeeds, so a
// failed browser-storage write can be retried by reloading the page.
export const faucetOutcome = readFaucetOutcome(location.search);

export function clearFaucetOutcome() {
  if (!faucetOutcome) return;
  const params = new URLSearchParams(location.search);
  if (CALLBACK.some((name) => params.get(name) !== callbackParams.get(name))) return;
  for (const name of CALLBACK) params.delete(name);
  const query = params.toString();
  history.replaceState(null, "", `${location.pathname}${query ? `?${query}` : ""}${location.hash}`);
}
