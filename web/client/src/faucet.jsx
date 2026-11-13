// Welcome-only faucets submit directly; configured logins retain their
// provider chooser. Capability checks run in the background, without a manual
// status control or a balance gate on idempotent welcome recovery.
import { useEffect, useRef, useState } from "react";
import { Popover } from "./components/interior/popover";
import { PressDepth } from "./components/interior/press-depth";
import { WELCOME_RETRY, retryWelcome } from "./captcha.js";
import { FAUCET } from "./client-wallet.js";
import { createFaucetActions, discoverFaucetActions } from "./get-coins.js";
import { GetCoinsAction } from "./shell.jsx";

const PROVIDERS = { github: "GitHub", google: "Google", x: "X" };

export function GetCoinsControls({ providers, welcome, busy, onWelcome, onSignIn }) {
  const [open, setOpen] = useState(false);
  useEffect(() => { if (!providers.length) setOpen(false); }, [providers.length]);
  if (!providers.length) {
    return welcome ? <GetCoinsAction onClick={onWelcome} disabled={busy} aria-busy={busy} /> : null;
  }
  return (
    <Popover label="Get coins" open={open} onOpenChange={setOpen} side="top" align="center"
      className="w-[240px] p-2.5!" trigger={<GetCoinsAction disabled={busy} />}>
      <div className="flex flex-col gap-2">
        <p className="text-[12.5px] leading-snug">Sign in to claim coins</p>
        {providers.map(provider => <PressDepth key={provider} onClick={() => onSignIn(provider)} disabled={busy}>{PROVIDERS[provider]}</PressDepth>)}
        {welcome && <PressDepth onClick={onWelcome} disabled={busy}>Welcome coins</PressDepth>}
      </div>
    </Popover>
  );
}

export function GetCoins({ request, onResult }) {
  const [busy, setBusy] = useState(false);
  const [providers, setProviders] = useState([]);
  const [providersChecked, setProvidersChecked] = useState(false);
  const [welcome, setWelcome] = useState(false);
  const blocked = useRef(false);
  const requestRef = useRef(request);
  const resultRef = useRef(onResult);
  requestRef.current = request;
  resultRef.current = onResult;
  const [actions] = useState(() => createFaucetActions({
    request: () => requestRef.current(), submit: retryWelcome, faucet: FAUCET,
    navigate: url => location.assign(url), onBusy: setBusy,
    onResult: result => resultRef.current?.(result),
    onUnavailable: () => { blocked.current = true; setWelcome(false); },
  }));
  useEffect(() => {
    let generation = 0, active = true;
    const check = () => {
      const current = ++generation;
      blocked.current = false;
      discoverFaucetActions({
        faucet: FAUCET, retry: WELCOME_RETRY,
        onProviders: value => { if (active && current === generation) { setProviders(value); setProvidersChecked(true); } },
        // Retain known logins on a transport failure: never silently switch
        // a provider chooser into a welcome request during a refresh.
        onProvidersError: () => { if (active && current === generation) setProvidersChecked(true); },
        onWelcome: value => { if (active && current === generation) setWelcome(value && !blocked.current); },
      });
    };
    const visible = () => { if (document.visibilityState === "visible") check(); };
    check();
    window.addEventListener("online", check);
    document.addEventListener("visibilitychange", visible);
    return () => { active = false; window.removeEventListener("online", check); document.removeEventListener("visibilitychange", visible); };
  }, []);
  return <GetCoinsControls providers={providers} welcome={welcome && providersChecked} busy={busy} onWelcome={actions.welcome} onSignIn={actions.signIn} />;
}

const RESULTS = {
  paid: { title: "Coins on the way", description: "They show here once the faucet's payment lands." },
  empty: { title: "The faucet is empty", description: "It has too few coins left to pay you.", error: true },
  busy: { title: "The faucet is busy", description: "Try again in a minute.", error: true },
  expired: { title: "The sign-in expired", description: "Choose a sign-in provider from Get coins again.", error: true },
  denied: { title: "Sign-in cancelled", error: true },
  request: { title: "Could not get coins", description: "The faucet could not pay this wallet's request.", error: true },
  failed: { title: "Could not get coins", description: "The sign-in or the payment failed. Try again.", error: true },
};

function readResult() {
  const params = new URLSearchParams(location.search);
  const outcome = params.get("faucet");
  if (!outcome) return null;
  const next = Number(params.get("next"));
  params.delete("faucet");
  params.delete("next");
  const query = params.toString();
  history.replaceState(null, "", `${location.pathname}${query ? `?${query}` : ""}${location.hash}`);
  if (outcome === "claimed") {
    const hours = Math.max(1, Math.ceil((next * 1000 - Date.now()) / 3_600_000));
    return { title: "Already claimed today", description: `This account can get coins again in ${hours === 1 ? "an hour" : `${hours} hours`}.`, error: true };
  }
  return RESULTS[outcome] ?? RESULTS.failed;
}

// What the faucet sent the browser back with, read as the page loads.
const result = readResult();

// That result, as a banner.
export function useFaucetResult() {
  return useState(result);
}
