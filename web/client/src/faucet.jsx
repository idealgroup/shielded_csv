// Welcome-only faucets submit directly; configured logins retain their
// provider chooser. Capability checks run in the background, without a manual
// status control or a balance gate on idempotent welcome recovery.
//
// A sign-in gets the wallet thirty days of claim tokens, one a day
// (get-coins.js), and pays nothing itself: back from it, the app fetches the
// tokens and claims today's at once. While a token for today is kept the
// chooser offers Claim coins with no sign-in, and a provider already signed
// in with in the last thirty days is not offered again. Google (private) proves the
// sign-in in the browser, in the background of this page, so the faucet
// never sees the account (get-coins.js, private-prover.js).
import { useEffect, useRef, useState } from "react";
import { Popover } from "./components/interior/popover";
import { PressDepth } from "./components/interior/press-depth";
import { WELCOME_RETRY, retryWelcome } from "./captcha.js";
import { FAUCET } from "./client-wallet.js";
import { createFaucetActions, createTokenStore, discoverFaucetActions } from "./get-coins.js";
import { PrivateSignInInfo } from "./private-info.jsx";
import { proveSignIn, verifySignIn } from "./private-prover.js";
import { GetCoinsAction } from "./shell.jsx";

const PROVIDERS = { github: "GitHub", google: "Google", x: "X", "google-private": "Google (private)" };

// `providers` are the faucet's logins; `signable` those a sign-in would get
// new tokens from (all of them unless told otherwise); `claimable` whether
// a token for today is kept.
export function GetCoinsControls({ providers, signable = providers, claimable = false, welcome, busy, onWelcome, onSignIn, onClaim }) {
  const [open, setOpen] = useState(false);
  useEffect(() => { if (!providers.length) setOpen(false); }, [providers.length]);
  if (!providers.length) {
    return welcome ? <GetCoinsAction onClick={onWelcome} disabled={busy} aria-busy={busy} /> : null;
  }
  return (
    <Popover label="Get coins" open={open} onOpenChange={setOpen} side="top" align="center"
      className="w-[240px] p-2.5!" trigger={<GetCoinsAction disabled={busy} />}>
      <div className="flex flex-col gap-2">
        {claimable && <PressDepth className="w-full" onClick={() => { setOpen(false); onClaim(); }} disabled={busy}>Claim coins</PressDepth>}
        {signable.length > 0 && <p className="text-[12.5px] leading-snug">{claimable ? "Or sign in with another account" : "Sign in to claim coins"}</p>}
        {!claimable && !signable.length && <p className="text-[12.5px] leading-snug">Today's coins are claimed. Come back tomorrow.</p>}
        {signable.map(provider => <PressDepth key={provider} className="w-full" onClick={() => onSignIn(provider)} disabled={busy}>{PROVIDERS[provider]}</PressDepth>)}
        {welcome && <PressDepth className="w-full" onClick={onWelcome} disabled={busy}>Welcome coins</PressDepth>}
      </div>
    </Popover>
  );
}

// `tokens` is the wallet's side of the claim tokens (client-wallet.js's
// `faucetTokens`, behind the wallet's opening); `store` where they are kept,
// this browser's storage unless given.
export function GetCoins({ request, onResult, tokens, store }) {
  const [busy, setBusy] = useState(false);
  // Find out more, for a private sign-in: whether it is open, and the
  // sign-in's proof once made.
  const [explaining, setExplaining] = useState(false);
  const [proved, setProved] = useState(null);
  const [providers, setProviders] = useState([]);
  const [offer, setOffer] = useState({ claimable: false, signable: null });
  const known = useRef({ status: null, providers: [] });
  const restored = useRef(false);
  const tokensRef = useRef(tokens);
  tokensRef.current = tokens;
  const [kept] = useState(() => store ?? (typeof localStorage === "undefined" ? null : createTokenStore({ storage: localStorage })));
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
    // A private sign-in's notices offer Find out more.
    onResult: result => resultRef.current?.(result?.private
      ? { ...result, action: <button type="button" className="underline underline-offset-2" onClick={() => setExplaining(true)}>Find out more</button> }
      : result),
    onProof: setProved,
    onUnavailable: () => { blocked.current = true; setWelcome(false); },
    tokens: tokensRef.current && {
      owner: () => tokensRef.current.owner(),
      requests: (...args) => tokensRef.current.requests(...args),
      finish: (...args) => tokensRef.current.finish(...args),
    },
    store: kept,
    session: typeof sessionStorage === "undefined" ? null : sessionStorage,
    origin: typeof location === "undefined" ? null : location.origin,
    prove: proveSignIn,
    onTokens: () => refresh.current(),
  }));
  // What the chooser offers, from the tokens kept: read again whenever they
  // may have changed.
  const refresh = useRef(() => {});
  refresh.current = () => {
    const { status, providers } = known.current;
    actions.view(status, providers).then(setOffer).catch(() => {});
  };
  useEffect(() => {
    let generation = 0, active = true;
    const check = () => {
      const current = ++generation;
      blocked.current = false;
      discoverFaucetActions({
        faucet: FAUCET, retry: WELCOME_RETRY,
        onProviders: value => { if (active && current === generation) { known.current.providers = value; setProviders(value); setProvidersChecked(true); } },
        onStatus: status => {
          if (!active || current !== generation) return;
          known.current.status = status;
          refresh.current();
          // A wallet restored here fetches the tokens its sign-ins got:
          // asked once a page load, not at every recheck.
          if (!restored.current) { restored.current = true; actions.restore(status, known.current.providers); }
        },
        // Retain known logins on a transport failure: never silently switch
        // a provider chooser into a welcome request during a refresh.
        onProvidersError: () => { if (active && current === generation) setProvidersChecked(true); },
        onWelcome: value => { if (active && current === generation) setWelcome(value && !blocked.current); },
      });
    };
    const visible = () => { if (document.visibilityState === "visible") check(); };
    check();
    // Back from a sign-in: fetch the tokens and claim today's, once.
    const provider = issued;
    issued = null;
    if (provider) actions.resume(provider);
    // Back from Google with a private sign-in: prove it in the background.
    const prove = proving;
    proving = false;
    if (prove) actions.provePrivate();
    window.addEventListener("online", check);
    document.addEventListener("visibilitychange", visible);
    return () => { active = false; window.removeEventListener("online", check); document.removeEventListener("visibilitychange", visible); };
  }, []);
  // A list, not a fragment: with nothing to offer and nothing open, nothing
  // is rendered.
  return [
    <GetCoinsControls key="controls" providers={providers} signable={offer.signable ?? providers} claimable={offer.claimable} welcome={welcome && providersChecked} busy={busy}
      onWelcome={actions.welcome} onSignIn={actions.signIn} onClaim={actions.claim} />,
    explaining && <PrivateSignInInfo key="info" open onClose={() => setExplaining(false)} proved={proved} verify={verifySignIn} />,
  ];
}

// How a sign-in ended, when it did not end in tokens.
const RESULTS = {
  expired: { title: "The sign-in expired", description: "Choose a sign-in provider from Get coins again.", error: true },
  denied: { title: "Sign-in cancelled", error: true },
  request: { title: "Could not get coins", description: "The faucet could not take this wallet's sign-in. Reload the page and try again.", error: true },
  failed: { title: "Could not get coins", description: "The sign-in failed. Try again.", error: true },
};

// The provider of a sign-in the faucet just sent the browser back from,
// until `GetCoins` takes it up.
let issued = null;
// Whether a private sign-in came back from Google and waits to be proved.
let proving = false;

function readResult() {
  const params = new URLSearchParams(location.search);
  const outcome = params.get("faucet");
  if (!outcome) return null;
  const next = Number(params.get("next"));
  const provider = params.get("provider");
  params.delete("faucet");
  params.delete("next");
  params.delete("provider");
  const query = params.toString();
  history.replaceState(null, "", `${location.pathname}${query ? `?${query}` : ""}${location.hash}`);
  if (outcome === "issued") {
    issued = provider;
    return { title: "Getting coins…" };
  }
  if (outcome === "proving") {
    proving = true;
    return { title: "Proving your sign-in…" };
  }
  if (outcome === "claimed") {
    const days = Math.max(1, Math.ceil((next * 1000 - Date.now()) / 86_400_000));
    return { title: "This account is claiming in another wallet", description: `Its coins go to the wallet it signed in from, for thirty days from then. It can sign in from this one in ${days === 1 ? "a day" : `${days} days`}.`, error: true };
  }
  return RESULTS[outcome] ?? RESULTS.failed;
}

// What the faucet sent the browser back with, read as the page loads.
const result = readResult();

// That result, as a banner.
export function useFaucetResult() {
  return useState(result);
}
