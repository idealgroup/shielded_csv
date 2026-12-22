import { useEffect, useRef, useState } from "react";
import { FaucetClaimForm } from "./faucet-claim-form.jsx";
import { FaucetAmount, readFaucetOutcome, renewsOn } from "./faucet.jsx";
import { FAUCET_PROVIDERS, isFaucetProvider } from "./faucet-providers.js";
import { createFaucetActions, createTokenStore, dailyClaimsOff, discoverFaucetActions, running } from "./get-coins.js";
import { FaucetTipOffer } from "./faucet-tip-offer.jsx";
import { faucetNamesReturn, faucetOffer } from "./tips.js";

// Every sign-in has a claim key of its own, random and kept in this browser
// with the provider it was for. A provider's token requests come from the
// key, so a key used for two accounts would get both the same tokens: with a
// key each, several accounts of one provider each bring their own claims.
// `at` is when the sign-in set out, in milliseconds.
const KEYS = "glass_direct_faucet_keys";
// How long a key the faucet knows nothing of is kept: longer than a sign-in
// can stay open at the provider.
const UNUSED_KEY_MS = 60 * 60 * 1000;
const CLAIM_LOCK = "glass_direct_faucet_claim";
const PENDING = "glass_direct_faucet_signin";
const hex = bytes => Array.from(bytes, value => value.toString(16).padStart(2, "0")).join("");
const isKey = value => typeof value === "string" && /^[0-9a-f]{64}$/.test(value);
const newKey = () => hex(crypto.getRandomValues(new Uint8Array(32)));

function readKeys() {
  try {
    const kept = JSON.parse(localStorage.getItem(KEYS));
    return Array.isArray(kept) ? kept.filter(entry => isKey(entry?.key) && isFaucetProvider(entry.provider)) : [];
  } catch { return []; }
}

// Other tabs add and drop keys too: each change reads the list afresh.
const changeKeys = change => navigator.locks.request(KEYS, () => {
  localStorage.setItem(KEYS, JSON.stringify(change(readKeys())));
});

function destinationInput(input, walletOrigin) {
  if (!/^https?:\/\//i.test(input)) return input;
  const url = new URL(input);
  if (url.origin !== walletOrigin) throw new Error("Use a link copied from this network's wallet.");
  const fragment = new URLSearchParams(url.hash.slice(1));
  return fragment.get("pay") ?? url.searchParams.get("pay") ?? fragment.get("contact")?.split(",")[0] ?? "";
}

// `address` fills the field in while it is empty, for a page a wallet
// opened; `extra` are its own claim buttons, shown after the sign-ins.
// `launched`, for a page a wallet opened (`{ tipsFull }`: whether that
// wallet links as many X handles as it can), lets an X sign-in ask the
// faucet for a names sign-in with its return (`names=1`), which the page
// then offers the wallet (`FaucetTipOffer`): saved with the sign-in, since
// the page comes back from X with no wallet attached. A visit with no
// wallet (an address pasted) never asks, and is never offered.
export function DirectFaucet({ network, address = "", extra = [], walletAmount, launched = null }) {
  const launchedRef = useRef(launched);
  launchedRef.current = launched;
  const [offer, setOffer] = useState(null);
  const [input, setInput] = useState("");
  useEffect(() => { if (address) setInput(current => current || address); }, [address]);
  const [claims, setClaims] = useState(null);
  const [notice, setNotice] = useState(null);
  const [busy, setBusy] = useState(false);
  const [pending, setPending] = useState(null);
  const controller = useRef(null);

  useEffect(() => {
    let live = true, unlisten = () => {};
    const start = async () => {
      const [{ default: init, destination, token_requests, finish_tokens }, { default: wasm }] = await Promise.all([
        import("../pkg/glass_faucet.js"), import("../pkg/glass_faucet_bg.wasm"),
      ]);
      await init({ module_or_path: wasm });
      if (!live) return;
      const saved = JSON.parse(sessionStorage.getItem(PENDING) ?? "null");
      let login = isFaucetProvider(saved?.provider) && typeof saved.request === "string" && isKey(saved.key) ? saved : null;
      if (login) setInput(login.request);
      const outcome = readFaucetOutcome(location.search);
      const saveLogin = value => {
        if (value) sessionStorage.setItem(PENDING, JSON.stringify(value));
        else sessionStorage.removeItem(PENDING);
        login = value;
        setPending(value?.issued ? value : null);
      };
      // A names sign-in the faucet returned with: offered only for the
      // sign-in a wallet launched, and taken out of the address bar
      // whatever it is, so its code is kept nowhere.
      const names = faucetNamesReturn(location.hash);
      if (location.hash.startsWith("#names=")) {
        const url = new URL(location.href);
        url.hash = "";
        history.replaceState(null, "", url.href);
      }
      if (outcome && login) {
        if (outcome.resume === login.provider) {
          saveLogin({ ...login, issued: true });
          // Offered only for a code the faucet's own names service issued,
          // the one this page is configured with, and only to the wallet
          // app the sign-in was started for (saved with it, `wallet`): the
          // link puts the code in that app's address.
          const walletApp = network.faucet_wallet_origin ?? location.origin;
          const offer = login.launched && login.provider === "x" && login.wallet === walletApp ? faucetOffer(names, network.names) : null;
          if (offer) setOffer({ ...offer, walletApp });
        } else {
          setNotice({ title: "Sign-in did not go through", description: outcome.note, error: true });
          saveLogin(null);
        }
        const url = new URL(location.href);
        for (const name of ["faucet", "provider", "before"]) url.searchParams.delete(name);
        history.replaceState(null, "", url.href);
      } else if (login?.issued) {
        setPending(login);
      }

      // A faucet may reset its signing keys within a campaign, as staging
      // does on every deploy, and the old claims go with them: tokens are
      // kept under the first day's signing key and the claim key, each pair
      // with a store of its own, so an answer that comes late for an old
      // signing key leaves what was saved under the new one alone.
      const signing = status => status?.token_keys?.find(day => day.day === 0)?.key ?? "none";
      const stores = new Map();
      const store = new Proxy({}, {
        get: (_, method) => (owner, ...rest) => {
          if (!stores.has(owner)) stores.set(owner, createTokenStore({ storage: localStorage, key: `glass_direct_faucet_tokens_${owner}` }));
          return stores.get(owner)[method](owner, ...rest);
        },
      });
      if (login?.issued) setBusy(true);
      // Only a page a wallet launched, on a network with a tip service, for
      // a wallet with room for another handle.
      const optIn = () => !!launchedRef.current && !launchedRef.current.tipsFull && !!network.names;
      let status, amounts, providers = [], candidate, leaving = false, using = null, spare = newKey();
      // The faucet's day and signing keys change under an open tab, and a
      // claim reads them afresh: so does the view, keeping what it had when
      // the faucet does not answer.
      const discover = onProvidersError => discoverFaucetActions({
        faucet: network.faucet,
        onProviders: value => { providers = value; },
        onProvidersError,
        onWelcome: () => {},
        onFaucet: value => { status = value; },
        onAmounts: value => { amounts = value; },
      });
      // What the page offers: the faucet's sign-ins, and for each the claim key of a kept token to claim with
      // today. A sign-in is offered whatever was claimed before: another
      // account brings claims of its own. The next window's date shows
      // while a kept key is signed in for the window under way, also once
      // today's claim is made and only later days' tokens are left.
      const look = async () => {
        const tokens = {};
        let enrolled = false;
        // A sign-in kept from before the faucet raised its day-key epoch:
        // its day tokens no longer pay until the account signs in again.
        const stale = new Set(), current = new Set();
        for (const entry of readKeys()) {
          const view = await claimer(entry.key).view(status, [entry.provider]);
          enrolled ||= view.enrolled;
          if (view.renew.includes(entry.provider)) stale.add(entry.provider);
          if (view.covered.includes(entry.provider)) current.add(entry.provider);
          if (tokens[entry.provider]) continue;
          const kind = view.tokens[entry.provider];
          if (kind) tokens[entry.provider] = { key: entry.key, kind };
        }
        const kinds = providers.map(provider => tokens[provider]?.kind).filter(Boolean);
        const first = amounts?.first ?? amounts?.claim;
        const amount = kinds.length && !kinds.includes("first") ? amounts?.claim : first;
        return { offered: providers, tokens, first, amount: providers.length ? amount : null, renews: enrolled ? renewsOn(status) : null,
          renew: !dailyClaimsOff(status) && [...stale].some(provider => !current.has(provider)) };
      };
      // One at a time, in the order asked: an answer from before the day
      // turned must not land on top of one from after.
      let refreshing = Promise.resolve();
      const refresh = () => refreshing = refreshing.catch(() => {}).then(async () => {
        await discover(() => {});
        const view = await look();
        if (live) setClaims(view);
      });
      // The faucet's actions for one claim key.
      const claimers = new Map();
      const claimer = key => {
        if (claimers.has(key)) return claimers.get(key);
        const bytes = Uint8Array.from(key.match(/../g), byte => parseInt(byte, 16));
        const actions = createFaucetActions({
          faucet: network.faucet,
          request: () => candidate,
          namesOptIn: () => optIn(),
          tokens: {
            owner: status => `${signing(status)}.${key.slice(0, 16)}`,
            requests: (issuer, provider, keys) => token_requests(bytes, issuer, provider, keys),
            finish: (issuer, provider, keys, responses) => finish_tokens(bytes, issuer, provider, keys, responses),
          },
          store,
          onBusy: () => {},
          onResult: value => { if (live) setNotice(value); },
          onTokens: () => refresh().catch(() => {}),
          onPaid: () => { if (login?.issued) saveLogin(null); },
          // The sign-in's first claim was made before, here or for another
          // address: nothing is left to retry.
          onAnswer: outcome => { if (outcome === "spent" && login?.issued) saveLogin(null); },
          navigate: href => {
            const provider = new URL(href).pathname.split("/").at(-1);
            saveLogin({ provider, request: candidate, key: using, ...(optIn() ? { launched: true, wallet: network.faucet_wallet_origin ?? location.origin } : {}) });
            location.assign(href);
            leaving = true;
          },
        });
        claimers.set(key, actions);
        return actions;
      };
      const run = async operation => {
        setBusy(true);
        try { await navigator.locks.request(CLAIM_LOCK, () => live && operation()); }
        finally { if (live) setBusy(leaving); }
      };
      const resume = () => run(async () => {
        if (!login?.issued) return;
        candidate = login.request;
        const { key, provider } = login;
        await changeKeys(list => list.some(entry => entry.key === key) ? list : [...list, { key, provider, at: Date.now() }]);
        // The sign-in's first token alone: a later day's is the user's to
        // claim, for an address they give then. A first token spent already
        // is not taken for this address's payment, since the faucet does not
        // say where it went.
        return claimer(key).resume(provider, { first: true });
      });
      controller.current = {
        resume,
        cancelRetry: () => saveLogin(null),
        submit: (action, provider, value) => run(async () => {
          candidate = destination(destinationInput(value.trim(), network.faucet_wallet_origin), network);
          if (action === "signin") {
            // A key no sign-in has used, kept before the page leaves with
            // it, and never used for another: the faucet may have recorded
            // a sign-in that did not come back.
            using = spare;
            spare = newKey();
            await changeKeys(list => [...list, { key: using, provider, at: Date.now() }]);
            return claimer(using).signIn(provider);
          }
          const key = (await look()).tokens[provider]?.key;
          if (key) return claimer(key).claim(provider);
          setNotice({ title: "Nothing to claim today", description: "Sign in to claim.", error: true });
          await refresh();
        }),
      };
      await discover(() => { if (live && !login?.issued) setNotice({ title: "The faucet is unavailable", error: true }); });
      if (!live) return;
      const view = await look();
      if (!live) return;
      setClaims(view);
      // Back from the provider restores this page as it was left, busy with
      // the sign-in it was leaving for: nothing is under way any more.
      const restored = event => {
        if (!event.persisted || !leaving) return;
        leaving = false;
        setBusy(false);
        setNotice(null);
      };
      // A sign-in the faucet recorded may never have come back here, its tab
      // closed on the way: fetch the tokens of every kept key, on every
      // load, since nothing kept says which sign-ins finished. The claims on
      // offer do not wait for it. A lookup the faucet did not answer is made
      // again when the tab is shown or back online, at once if that came
      // while it was still out; once all were answered none is made again
      // until the faucet's signing key or the kept keys change. A key the
      // faucet has nothing for, in a campaign under way, is dropped once it
      // is an hour old: its sign-in never finished. A younger one may still
      // be at the provider in another tab.
      let recovered, recovering = false, wanted = false;
      const recover = async () => {
        if (login?.issued || !status) return;
        if (recovering) { wanted = true; return; }
        recovering = true;
        try {
          do {
            wanted = false;
            const asked = status;
            // Done is told by the keys this pass looked up: one another tab
            // adds meanwhile is not among them, and gets a pass of its own.
            let checked = readKeys();
            const mark = () => [signing(asked), ...checked.map(entry => entry.key)].join(" ");
            if (recovered === mark()) break;
            let answered = true;
            for (const { key, provider, at } of checked) {
              if (!(await claimer(key).restore(asked, [provider], { force: true, timeout: 15_000 }))) { answered = false; continue; }
              if (Date.now() - at < UNUSED_KEY_MS || running(asked) === null) continue;
              // A sign-in of an earlier day-key epoch has nothing on
              // record at this one, and may still hold its first token.
              const kept = await claimer(key).view(asked, [provider]);
              if (kept.covered.includes(provider) || kept.renew.includes(provider)) continue;
              await changeKeys(list => list.filter(entry => entry.key !== key));
              checked = checked.filter(entry => entry.key !== key);
            }
            if (answered) recovered = mark();
          } while (live && wanted);
        } finally { recovering = false; }
      };
      const shown = () => {
        if (document.hidden) return;
        refresh().catch(() => {}).then(recover);
      };
      window.addEventListener("pageshow", restored);
      window.addEventListener("online", shown);
      document.addEventListener("visibilitychange", shown);
      unlisten = () => {
        window.removeEventListener("pageshow", restored);
        window.removeEventListener("online", shown);
        document.removeEventListener("visibilitychange", shown);
      };
      if (login?.issued) await resume();
      else recover();
    };
    start().catch(error => {
      if (!live) return;
      setBusy(false);
      setNotice({ title: "Could not load claims", description: error?.message ?? String(error), error: true });
    });
    return () => { live = false; unlisten(); controller.current = null; };
  }, [network]);

  const submit = async (action, provider) => {
    if (busy || !controller.current) return;
    setNotice(null);
    try {
      if (action === "retry") await controller.current.resume();
      else await controller.current.submit(action, provider, input);
    } catch (error) {
      setNotice({ title: "Could not start the claim", description: error?.message ?? String(error), error: true });
    }
  };
  // Each of the faucet's sign-ins keeps its button, in the same place and
  // never greyed: it claims with a token kept for today, and signs in
  // otherwise. Another account may always sign in, and a sign-in the faucet
  // cannot take just now is turned away by the faucet, which says why.
  const actions = pending ? [{ id: "retry", label: "Retry claim", onClick: () => submit("retry") }]
    : [...Object.keys(FAUCET_PROVIDERS).filter(provider => claims?.offered.includes(provider)).map(provider => {
      const claim = Boolean(claims.tokens[provider]);
      return { id: provider,
        label: `${claim ? "Claim" : "Sign in"} with ${FAUCET_PROVIDERS[provider]}`,
        onClick: () => submit(claim ? "claim" : "signin", provider) };
    }), ...extra];
  return (
    <>
      <FaucetAmount amount={(pending ? claims?.first : claims?.amount) ?? walletAmount} />
      <FaucetClaimForm actions={actions} value={input} onChange={pending ? undefined : setInput} busy={busy}>
        <p className="text-[13px]">Copy a payment request with no fixed amount from your wallet's Request screen. Check your wallet for the payment after claiming.</p>
        {!claims && !notice && !pending && <p role="status" className="text-sm">Checking available claims…</p>}
        {notice && <p role={notice.error ? "alert" : "status"} className="text-sm">
          <strong>{notice.title}</strong>{notice.description && <> {notice.description}</>}
        </p>}
        {offer && <FaucetTipOffer signIn={offer} walletApp={offer.walletApp} onDismiss={() => setOffer(null)} />}
        {pending && <button type="button" className="rounded-lg border border-current px-3 py-2 disabled:opacity-45"
          disabled={busy} onClick={() => controller.current.cancelRetry()}>Back to claims</button>}
        {claims && !notice && !actions.length && <p role="status" className="text-sm">No claims are available right now.</p>}
        {claims?.renew && !pending && <p className="text-[13px]">Sign in again to keep getting daily coins.</p>}
        {claims?.renews && !pending && <p className="text-[13px]">Next reward on {claims.renews}.</p>}
      </FaucetClaimForm>
    </>
  );
}
