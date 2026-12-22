// The faucet is opened from Home's Get coins, not listed among the contacts;
// asking it is an ask like any other, kept as an Asked Faucet row in Activity
// until its payment shows there (main.jsx keeps the row). This file is what
// the faucet offers this browser, the faucet page's pane, and what a sign-in
// came back with.
//
// The faucet pays sign-ins during a campaign of a fixed run of days, or,
// where it repeats, during one window of days after another. A sign-in
// pays nothing itself: it gets the wallet a first claim token and one for
// each day left (get-coins.js), and back from it the app fetches them and
// claims the first at once (use-faucet-asks.js). On a later day the pane
// offers Claim today's coins, with no sign-in. A new window has new keys,
// so the pane offers sign-in again once it starts. While the faucet pays no
// daily claims (`daily_claims` false), only a first token is offered and the
// pane says the faucet pays each account once. A faucet that raised its
// day-key epoch voided the day tokens it issued: the pane offers sign-in
// again to a wallet signed in before, to keep its daily coins coming.
import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { PressDepth } from "./components/interior/press-depth";
import { dailyClaimsOff, discoverFaucetActions } from "./get-coins.js";
import { faucetAskStalled, faucetAskWait, subscribeFaucetAskChecks } from "./faucet-asks.js";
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

// The day the next window of a repeating campaign starts, in words, when
// one is under way by the faucet's `status`: a wallet signed in for this
// window signs in again then for its next reward.
// Null for a campaign that does not repeat, or outside one.
export function renewsOn(status) {
  const { start, days, repeat } = status?.campaign ?? {};
  if (repeat !== true || !Number.isInteger(start) || !Number.isInteger(days) || !Number.isInteger(status.today)
    || status.today < start || status.today >= start + days) return null;
  return new Date((start + days) * 86_400_000).toLocaleDateString("en-GB", { day: "numeric", month: "long", timeZone: "UTC" });
}

// What the claim on offer pays: more for a sign-in's first.
export const claimAmount = (offers, claims) => (claims?.first ? offers.amounts.first ?? offers.amounts.claim : offers.amounts.claim);

// Render again when the next queued ask among `asks` becomes stalled, or
// when the wallet learns whether the faucet holds a welcome
// (`faucetAskCheck`), so its wording changes without waiting for some
// other update.
export function useFaucetStalled(asks) {
  const [, tick] = useState(0);
  // Before paint, and before the wallet's own check starts (a layout effect
  // of the app around this), so the answer is heard and a check under way
  // never shows the ask as stalled first.
  useLayoutEffect(() => subscribeFaucetAskChecks(() => tick((count) => count + 1)), []);
  const due = asks.filter((entry) => entry.state === "queued" && !faucetAskStalled(entry))
    .map((entry) => Date.parse(entry.created) + faucetAskWait(entry)).filter(Number.isFinite);
  const next = due.length ? Math.min(...due) : null;
  useEffect(() => {
    if (next === null) return;
    const timer = setTimeout(() => tick((count) => count + 1), Math.max(0, next - Date.now()) + 50);
    return () => clearTimeout(timer);
  }, [next]);
}

export function FaucetAmount({ amount }) {
  return amount ? <div className="text-center text-[34px] font-semibold leading-tight tracking-tight tabular-nums">{formatBtc(amount)}</div> : null;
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
export function FaucetPane({ offers, ask, asks = ask ? [ask] : [], askedAgo, welcomed, welcomedAgo, busy, onWelcome, onSignIn, onClaim, claims, notice, coordinationAvailable = true, renderActions }) {
  const canWelcome = offers.welcome && !welcomed;
  const claimable = Boolean(claims?.claimable);
  const signIns = signable(offers, claims);
  // The faucet pays no day's tokens now: as the kept tokens were read, or,
  // before they are, as its status says.
  const dailyOff = claims?.daily === false || (claims?.daily === undefined && dailyClaimsOff(offers.status));
  // Every sign-in keeps its button, greyed out when there is nothing to
  // press it for: its coins are claimed for today, or the faucet is not
  // taking sign-ins. One with coins to claim reads Claim instead of Ask.
  const tokens = claims?.tokens ?? (claimable && claims.provider ? { [claims.provider]: claims.first ? "first" : "day" } : {});
  const providers = [...new Set([...offers.providers, ...Object.keys(tokens)])].filter((provider) => FAUCET_PROVIDERS[provider]);
  const signInButtons = providers.map((provider) => {
    const name = FAUCET_PROVIDERS[provider];
    if (tokens[provider]) return { provider, label: renderActions ? `Claim with ${name}` : `Claim today's ${name} coins`, onClick: address => onClaim(provider, address) };
    if (signIns.includes(provider)) return { provider, label: renderActions ? `Sign in with ${name}` : `Ask with ${name}`, onClick: address => onSignIn(provider, address) };
    return { provider, label: claims?.covered?.includes(provider) ? `${name} coins claimed${dailyOff ? "" : " today"}` : `Ask with ${name}`, off: true };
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
  const renews = renewsOn(offers.status);
  // A sign-in made before the faucet raised its day-key epoch, whose day
  // tokens it voided: signing in again renews them.
  const stale = !dailyOff && Boolean(claims?.renew?.some((provider) => signIns.includes(provider)));
  const listed = states.filter(({ entry, line }) => !(entry.provider && entry.state === "failed" && entry.refused && !line));
  const welcome = states.find(({ entry }) => !entry.provider);
  const waiting = states.some((state) => state.waiting);
  const amount = asks[0]?.amount ?? (canWelcome ? offers.amounts.welcome
    : claimable ? claimAmount(offers, claims)
    : signIns.length ? offers.amounts.first ?? offers.amounts.claim
    : offers.providers.length ? offers.amounts.claim : null);
  const said = !coordinationAvailable
    ? "This browser cannot coordinate faucet requests across tabs. Use HTTPS and an up-to-date browser."
    : canWelcome
      ? "The faucet pays each new wallet once."
      : claimable
        ? `${dailyOff ? "Your" : "Today's"} coins are ready. No sign-in needed.`
      : signIns.length
        ? (stale
          ? "Sign in again to keep getting daily coins."
          : renews
          ? "Sign in to claim coins."
          : dailyOff ? "Sign in to ask: the faucet pays each account once."
            : "Sign in to ask: the faucet pays each account once a day while its campaign runs.")
      : offers.providers.length && claims && !claims.enrolled
        ? "The faucet is not taking sign-ins now."
      : offers.providers.length
        ? (dailyOff ? "This wallet's coins are claimed. The faucet is not paying daily coins now."
          : "Today's coins are claimed. Come back tomorrow.")
        : welcomed
          ? `Welcomed ${welcomedAgo}, nothing more to ask`
          : "The faucet has nothing to pay right now.";
  // A wallet signed in for this window is told when the next window, and
  // the sign-in it takes, starts; before any sign-in there is nothing to
  // tell.
  const renewal = renews && claims?.enrolled && coordinationAvailable && !canWelcome
    ? ` Next reward on ${renews}.` : "";
  const line = said + renewal;
  const welcomeLabel = welcome?.recovery ? "Retry recovery"
    : welcome?.interrupted || welcome?.entry.state === "queued" ? "Retry welcome" : "Ask Faucet";
  const welcomeAction = canAskWelcome(welcome)
    ? { id: "welcome", label: welcomeLabel, onClick: onWelcome }
    : (offers.welcome || welcomed || offers.amounts.welcome) && {
      id: "welcome", label: welcomed ? "Welcome coins claimed" : "Ask Faucet", off: true,
    };
  const actions = [
    ...(namelessClaim ? [{ id: "claim", label: "Claim today's coins", onClick: address => onClaim(undefined, address) }] : []),
    ...signInButtons.map(item => ({ ...item, id: item.provider })),
    ...(welcomeAction ? [welcomeAction] : []),
  ];
  return (
    <div className={renderActions ? "flex flex-col gap-4" : "flex min-h-0 flex-1 flex-col justify-end"}>
      {renderActions ? renderActions(actions, busy || waiting || !coordinationAvailable, amount) : <FaucetAmount amount={amount} />}
      <div className="flex min-h-0 flex-1 flex-col items-center justify-center gap-2 overflow-y-auto px-3 text-center">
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
      {!renderActions && coordinationAvailable && !waiting && (
          <div className="flex flex-col gap-2">
            {actions.map(({ id, label, onClick, off }) => (
              <PressDepth key={id} onClick={() => onClick?.()} disabled={busy || Boolean(off)} wrapperClassName="w-full" className="h-10! w-full">
                {label}
              </PressDepth>
            ))}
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
  inactive: "This account has too little activity to join. Sign in with an account you actively use",
  request: "The faucet could not take this wallet's sign-in",
  failed: "The sign-in failed",
};

// The cutoff the faucet turned an account away by, as a day in words.
export function tooNew(before) {
  const date = /^\d{4}-\d{2}-\d{2}$/.test(before ?? "") ? new Date(`${before}T00:00:00Z`) : null;
  const day = date && !Number.isNaN(date.getTime())
    ? date.toLocaleDateString("en-GB", { day: "numeric", month: "long", year: "numeric", timeZone: "UTC" }) : null;
  return `This account is too new: the faucet pays accounts made before ${day ?? "its cutoff date"}`;
}

// A GitHub account turned away for too little activity: the faucet counts
// repositories, issues, pull requests and reviews made before its cutoff,
// never commits. X's wording (OUTCOMES.inactive) is the default for any
// other provider, or none given.
export function tooQuiet(provider) {
  if (provider !== "github") return OUTCOMES.inactive;
  return "This GitHub account shows too little public activity: the faucet counts repositories, issues, "
    + "pull requests and reviews, not commits. Sign in with an account you actively use";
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
  if (outcome === "inactive") {
    return { state: "failed", note: tooQuiet(params.get("provider")), refused: true };
  }
  return { state: "failed", note: OUTCOMES[outcome] ?? OUTCOMES.failed, refused: true };
}
