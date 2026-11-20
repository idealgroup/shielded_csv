import { useEffect, useRef, useState } from "react";
import { readFaucetOutcome } from "./faucet.jsx";
import { FAUCET_PROVIDERS, isFaucetProvider } from "./faucet-providers.js";
import { createFaucetActions, createTokenStore, discoverFaucetActions } from "./get-coins.js";

const KEY = "glass_direct_faucet_key";
const CLAIM_LOCK = "glass_direct_faucet_claim";
const PENDING = "glass_direct_faucet_signin";
const hex = bytes => Array.from(bytes, value => value.toString(16).padStart(2, "0")).join("");

async function claimKey() {
  return navigator.locks.request(KEY, () => {
    let key = localStorage.getItem(KEY);
    if (key === null) {
      key = hex(crypto.getRandomValues(new Uint8Array(32)));
      localStorage.setItem(KEY, key);
    }
    if (!/^[0-9a-f]{64}$/.test(key)) throw new Error("The saved faucet claim key is invalid.");
    return { key, bytes: Uint8Array.from(key.match(/../g), byte => parseInt(byte, 16)) };
  });
}

function destinationInput(input, walletOrigin) {
  if (!/^https?:\/\//i.test(input)) return input;
  const url = new URL(input);
  if (url.origin !== walletOrigin) throw new Error("Use a link copied from the staging wallet.");
  const fragment = new URLSearchParams(url.hash.slice(1));
  return fragment.get("pay") ?? url.searchParams.get("pay") ?? fragment.get("contact")?.split(",")[0] ?? "";
}

export function DirectFaucet({ network }) {
  const [input, setInput] = useState("");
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
      const { key, bytes } = await claimKey();
      if (!live) return;
      const saved = JSON.parse(sessionStorage.getItem(PENDING) ?? "null");
      let login = isFaucetProvider(saved?.provider) && typeof saved.request === "string" ? saved : null;
      if (login) setInput(login.request);
      const outcome = readFaucetOutcome(location.search);
      const saveLogin = value => {
        if (value) sessionStorage.setItem(PENDING, JSON.stringify(value));
        else sessionStorage.removeItem(PENDING);
        login = value;
        setPending(value?.issued ? value : null);
      };
      if (outcome && login) {
        if (outcome.resume === login.provider) saveLogin({ ...login, issued: true });
        else {
          setNotice({ title: "Sign-in did not go through", description: outcome.note, error: true });
          saveLogin(null);
        }
        const url = new URL(location.href);
        for (const name of ["faucet", "provider", "before"]) url.searchParams.delete(name);
        history.replaceState(null, "", url.href);
      } else if (login?.issued) {
        setPending(login);
      }

      // Staging resets its signing keys on deploy, including within a
      // campaign, and the old browser's claims go with them: tokens are kept
      // under the first day's key, the browser's own where none is published.
      // Each key has a store of its own, so an answer that comes late for an
      // old key leaves what was saved under the new one alone.
      const ownerOf = status => status?.token_keys?.find(day => day.day === 0)?.key ?? key;
      const stores = new Map();
      const store = new Proxy({}, {
        get: (_, method) => (owner, ...rest) => {
          if (!stores.has(owner)) stores.set(owner, createTokenStore({ storage: localStorage, key: `glass_direct_faucet_tokens_${owner}` }));
          return stores.get(owner)[method](owner, ...rest);
        },
      });
      if (login?.issued) setBusy(true);
      let status, providers = [], candidate, leaving = false;
      // The faucet's day and signing keys change under an open tab, and a
      // claim reads them afresh: so does the view, keeping what it had when
      // the faucet does not answer.
      const discover = onProvidersError => discoverFaucetActions({
        faucet: network.faucet,
        onProviders: value => { providers = value; },
        onProvidersError,
        onWelcome: () => {},
        onFaucet: value => { status = value; },
      });
      // One at a time, in the order asked: an answer from before the day
      // turned must not land on top of one from after.
      let refreshing = Promise.resolve();
      const refresh = () => refreshing = refreshing.catch(() => {}).then(async () => {
        await discover(() => {});
        const view = await actions.view(status, providers);
        if (live) setClaims(view);
      });
      const actions = createFaucetActions({
        faucet: network.faucet,
        request: () => candidate,
        tokens: {
          owner: ownerOf,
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
          saveLogin({ provider, request: candidate });
          location.assign(href);
          leaving = true;
        },
      });
      const run = async operation => {
        setBusy(true);
        try { await navigator.locks.request(CLAIM_LOCK, () => live && operation()); }
        finally { if (live) setBusy(leaving); }
      };
      const resume = () => run(() => {
        if (!login?.issued) return;
        candidate = login.request;
        // The sign-in's first token alone: a later day's is the user's to
        // claim, for an address they give then. A first token spent already
        // is not taken for this address's payment, since the faucet does not
        // say where it went.
        return actions.resume(login.provider, { first: true });
      });
      controller.current = {
        resume,
        cancelRetry: () => saveLogin(null),
        submit: (action, provider, value) => run(async () => {
          candidate = destination(destinationInput(value.trim(), network.faucet_wallet_origin), network.courier, network.chain);
          if (action === "signin") await actions.signIn(provider);
          else await actions.claim(provider);
        }),
      };
      await discover(() => { if (live && !login?.issued) setNotice({ title: "The faucet is unavailable", error: true }); });
      if (!live) return;
      const view = await actions.view(status, providers);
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
      // closed on the way: fetch its tokens with this browser's key, on every
      // load, since nothing kept says whether one was started. The claims on
      // offer do not wait for it. A lookup the faucet did not answer is made
      // again when the tab is shown or back online, at once if that came
      // while it was still out; one that was answered is not made again
      // until the faucet's signing key changes.
      let recovered, recovering = false, wanted = false;
      const recover = async () => {
        if (login?.issued || !status) return;
        if (recovering) { wanted = true; return; }
        recovering = true;
        try {
          do {
            wanted = false;
            const owner = ownerOf(status);
            if (recovered === owner) break;
            if (await actions.restore(status, providers, { force: true, timeout: 15_000 })) recovered = owner;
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
  const button = "rounded-xl border border-current px-3 py-2 text-sm disabled:opacity-45";
  return (
    <>
      <label className="flex flex-col gap-2 text-sm">
        Staging wallet address or payment request
        <input className="rounded-lg border border-current bg-transparent px-3 py-2" value={input}
          onChange={event => setInput(event.target.value)} disabled={busy || Boolean(pending)}
          autoComplete="off" autoCapitalize="none" spellCheck={false} maxLength={2048} />
      </label>
      <p className="text-[13px]">Use a staging receiving address or copy a payment request with no fixed amount. Check your wallet for the payment after claiming.</p>
      {!claims && !notice && !pending && <p role="status" className="text-sm">Checking available claims…</p>}
      {notice && <p role={notice.error ? "alert" : "status"} className="text-sm">
        <strong>{notice.title}</strong>{notice.description && <> {notice.description}</>}
      </p>}
      {pending ? <>
        <button type="button" className={button} disabled={busy} onClick={() => submit("retry")}>Retry claim</button>
        <button type="button" className={button} disabled={busy} onClick={() => controller.current.cancelRetry()}>Back to claims</button>
      </> :
        claims && [...new Set([...claims.signable, ...Object.keys(claims.tokens)])].map(provider => {
          const claim = Boolean(claims.tokens[provider]);
          return <button type="button" className={button} key={provider} disabled={busy || !input.trim()}
            onClick={() => submit(claim ? "claim" : "signin", provider)}>
            {claim ? `Claim with ${FAUCET_PROVIDERS[provider]}` : `Sign in with ${FAUCET_PROVIDERS[provider]}`}
          </button>;
        })}
      {claims && !notice && !pending && !claims.signable.length && !Object.keys(claims.tokens).length &&
        <p role="status" className="text-sm">No claims are available right now.</p>}
    </>
  );
}
