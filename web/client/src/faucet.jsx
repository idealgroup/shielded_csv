// The faucet is a contact: Request lists it among the contacts while it has
// something to pay, and asking it is an ask like any other, kept as an
// Asked Faucet row in Activity until its payment shows there (main.jsx
// keeps the row). This file is what the faucet offers this browser, the
// pane a picked Faucet shows, and what a sign-in came back with.
import { useCallback, useEffect, useRef, useState } from "react";
import { PressDepth } from "./components/interior/press-depth";
import { WELCOME_RETRY } from "./captcha.js";
import { FAUCET } from "./client-wallet.js";
import { discoverFaucetActions } from "./get-coins.js";
import { faucetAskIsUncertain } from "./faucet-attempts.js";
import { formatBtc } from "./shell.jsx";

const PROVIDERS = { github: "GitHub", google: "Google", x: "X" };

// What the faucet offers: its sign-ins (`providers`), whether the wallet
// server passes welcomes on (`welcome`), and what each pays (`amounts`,
// `{ welcome, claim }`, null where the faucet did not say). Checked in the
// background, and again when the browser comes back online or to the tab.
export function useFaucetOffers() {
  const [providers, setProviders] = useState([]);
  const [welcome, setWelcome] = useState(false);
  const [amounts, setAmounts] = useState({ welcome: null, claim: null });
  const blocked = useRef(false);
  const onUnavailable = useCallback((reason) => {
    if (reason !== "disabled" && reason !== "request") return;
    blocked.current = true;
    setWelcome(false);
  }, []);
  useEffect(() => {
    if (!FAUCET) return;
    let generation = 0, active = true;
    const check = () => {
      const current = ++generation;
      blocked.current = false;
      const fresh = () => active && current === generation;
      discoverFaucetActions({
        faucet: FAUCET, retry: WELCOME_RETRY,
        onProviders: value => { if (fresh()) setProviders(value); },
        // Known sign-ins are kept on a transport failure.
        onProvidersError: () => {},
        // A capability check already under way cannot undo a later hard
        // refusal. Only a new check clears that suppression.
        onWelcome: value => { if (fresh()) setWelcome(value && !blocked.current); },
        onAmounts: value => { if (fresh()) setAmounts(value); },
      });
    };
    const visible = () => { if (document.visibilityState === "visible") check(); };
    check();
    window.addEventListener("online", check);
    document.addEventListener("visibilitychange", visible);
    return () => { active = false; window.removeEventListener("online", check); document.removeEventListener("visibilitychange", visible); };
  }, []);
  return { providers, welcome, amounts, onUnavailable };
}

// Whether there is something to ask the faucet for: a sign-in's daily
// coins, or the welcome of a wallet it has not paid yet.
export function faucetPays({ offers, welcomed }) {
  return offers.providers.length > 0 || (offers.welcome && !welcomed);
}

// The line under the Faucet's name among Request's contacts.
export function faucetLine({ offers, welcomed, welcomedAgo }) {
  if (offers.welcome && !welcomed) return offers.amounts.welcome ? `Pays ${formatBtc(offers.amounts.welcome)} to each new wallet` : "Pays each new wallet its first coins";
  if (offers.providers.length) return offers.amounts.claim ? `Pays ${formatBtc(offers.amounts.claim)} a day to each sign-in` : "Pays each sign-in once a day";
  return welcomed ? `Welcomed ${welcomedAgo}` : "Nothing to ask for now";
}

// The pane of a picked Faucet: what it pays is fixed, so there is no pad
// and no message, only where the ask stands and, while there is something
// to ask, a button: Ask Faucet for the welcome, one per sign-in for a
// sign-in faucet's daily coins. `ask`: the ask on record (`state`: "asked"
// while it is on its way to the faucet, "queued" once the faucet has it,
// "failed" with a `note` when it never got there, "interrupted" when its
// page returned before admission answered, "recovering" when proof recovery
// was requested), or null. Scheduling recovery does not confirm receipt,
// and a stopped recovery can be requested again.
export function FaucetPane({ offers, ask, askedAgo, welcomed, welcomedAgo, busy, onWelcome, onSignIn, notice, coordinationAvailable = true }) {
  const canWelcome = offers.welcome && !welcomed;
  const recovering = ask?.state === "recovering";
  const recovery = ask?.recovery || recovering;
  const uncertain = coordinationAvailable && faucetAskIsUncertain(ask, busy);
  const interrupted = ask?.state === "interrupted" || (uncertain && !ask.provider);
  const restart = uncertain && ask.provider;
  const waiting = ask && ((ask.state === "asked" && !uncertain) || ask.state === "queued");
  const amount = ask?.amount ?? (canWelcome ? offers.amounts.welcome : offers.providers.length ? offers.amounts.claim : null);
  const line = !coordinationAvailable
    ? "This browser cannot coordinate faucet requests across tabs. Use HTTPS and an up-to-date browser."
    : restart
    ? "Sign-in may still be open in another tab. Restart it to choose a sign-in again."
    : interrupted
    ? ask.note || "Welcome submission may have been interrupted. Retry checks the same request."
    : ask?.state === "asked"
      ? "Asking the faucet…"
      : ask?.state === "queued"
        ? `Asked ${askedAgo}. The coins show in Activity once the faucet's payment lands.`
        : recovering
          ? "Proof recovery requested. Retry if the coins do not arrive."
          : recovery
            ? "Recover the existing payment proof. This does not create another coin."
            : canWelcome
              ? "The faucet pays each new wallet once."
              : offers.providers.length
                ? "Sign in to ask: the faucet pays each account once a day."
                : welcomed
                  ? offers.welcome
                    ? `Welcomed ${welcomedAgo}. Recover its proof if the payment is missing.`
                    : `Welcomed ${welcomedAgo}, nothing more to ask`
                  : "The faucet has nothing to pay right now.";
  return (
    <div className="flex min-h-0 flex-1 flex-col justify-end">
      <div className="flex min-h-0 flex-1 flex-col items-center justify-center gap-2 px-3 text-center">
        {amount ? <div className="text-[34px] font-semibold leading-tight tracking-tight tabular-nums">{formatBtc(amount)}</div> : null}
        {ask?.state === "failed" && <p className="text-[13px] leading-snug text-red-600 dark:text-red-400">Not queued: {ask.note || "the faucet did not take the ask"}</p>}
        {notice && (
          <div role={notice.error ? "alert" : "status"} className={`text-[13px] leading-snug ${notice.error ? "text-red-600 dark:text-red-400" : ""}`}>
            <p className="font-semibold">{notice.title}</p>
            {notice.description && <p>{notice.description}</p>}
          </div>
        )}
        <p className="text-[13px] leading-snug">{line}</p>
      </div>
      {coordinationAvailable && !waiting && (
        <div className="flex flex-col gap-2">
          {offers.providers.map(provider => (
            <PressDepth key={provider} onClick={() => onSignIn(provider)} disabled={busy} wrapperClassName="w-full" className="h-10! w-full">
              {restart ? "Restart with" : "Ask with"} {PROVIDERS[provider]}
            </PressDepth>
          ))}
          {offers.welcome && (
            <PressDepth onClick={onWelcome} disabled={busy} wrapperClassName="w-full" className="h-10! w-full">
              {recovery ? "Retry recovery" : interrupted ? "Retry welcome" : welcomed ? "Recover proof" : "Ask Faucet"}
            </PressDepth>
          )}
        </div>
      )}
    </div>
  );
}

// What a sign-in ended with, for the ask it was made for: the faucet sends
// the browser back with `?faucet=<outcome>`.
const OUTCOMES = {
  empty: "The faucet is empty",
  busy: "The faucet is busy, try again in a minute",
  expired: "The sign-in expired",
  denied: "Sign-in cancelled",
  request: "The faucet could not pay this wallet's request",
  failed: "The sign-in or the payment failed",
};

function readOutcome() {
  const params = new URLSearchParams(location.search);
  const outcome = params.get("faucet");
  if (!outcome) return null;
  const next = Number(params.get("next"));
  params.delete("faucet");
  params.delete("next");
  const query = params.toString();
  history.replaceState(null, "", `${location.pathname}${query ? `?${query}` : ""}${location.hash}`);
  if (outcome === "paid") return { state: "queued", note: "" };
  if (outcome === "claimed") {
    const hours = Math.max(1, Math.ceil((next * 1000 - Date.now()) / 3_600_000));
    return { state: "failed", note: `Already claimed today, again in ${hours === 1 ? "an hour" : `${hours} hours`}` };
  }
  return { state: "failed", note: OUTCOMES[outcome] ?? OUTCOMES.failed };
}

// Read as the page loads, and taken out of the address bar: `{ state, note }`
// for the ask on record, or null.
export const faucetOutcome = readOutcome();
