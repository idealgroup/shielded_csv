const PROVIDERS = new Set(["github", "google", "x"]);
// The private Google sign-in (docs/wallet.md, Faucet): offered when the
// faucet's status carries `private_google`, and joined by a proof made in
// the browser, in the background of this page, instead of a login at the
// faucet.
export const PRIVATE_GOOGLE = "google-private";
// A private sign-in under way, kept for the tab while it is at Google:
// `{ keys, tokens, first, nonce, expiry }`.
export const PRIVATE_PENDING = "glass_private_login";
// Both Google sign-ins are one account's to the faucet, which files it the
// same whichever is used: the wallet makes the same token requests for
// either (the slot they derive for) and keeps their tokens as one, so the
// second gets nothing the first did not.
const slotOf = provider => (provider === PRIVATE_GOOGLE ? "google" : provider);
// Where /private/ leaves the fragment Google returned, for this app to take.
export const PRIVATE_RETURNED = "glass_private_return";

// Why a private sign-in ended without tokens.
const PRIVATE_FAILED = {
  denied: { title: "Sign-in cancelled" },
  expired: { title: "The sign-in expired", description: "Choose Google (private) from Get coins again." },
  key: { title: "Could not sign in", description: "The sign-in was not signed with a key the faucet knows. Try again." },
  client: { title: "Could not sign in", description: "The sign-in was for another app. Try again." },
  proof: { title: "Could not sign in", description: "The faucet did not accept the proof. Try again." },
  timeout: { title: "Could not sign in", description: "Proving took too long on this device. Try another sign-in." },
};
const signIns = status => [
  ...(Array.isArray(status?.providers) ? new Set(status.providers.filter(p => PROVIDERS.has(p))) : []),
  ...(typeof status?.private_google?.client_id === "string" ? [PRIVATE_GOOGLE] : []),
];

// Discover login and welcome support independently. A missing captcha endpoint
// must not hide configured login providers, and a status failure must not gate
// idempotent welcome recovery on balance or queue capacity.
export async function discoverFaucetActions({ faucet, retry, onProviders, onProvidersError = () => onProviders([]), onWelcome, onStatus = () => {} }) {
  await Promise.all([
    (async () => {
      if (!faucet) return onProviders([]);
      try {
        const res = await fetch(`${faucet}/status`, { signal: AbortSignal.timeout(8000) });
        if (!res.ok) throw new Error();
        const status = await res.json();
        onProviders(signIns(status));
        onStatus(status);
      } catch { onProvidersError(); }
    })(),
    (async () => {
      if (!retry) return onWelcome(false);
      try {
        const res = await fetch(retry, { signal: AbortSignal.timeout(8000) });
        onWelcome(Boolean(res.ok && (await res.json())?.enabled === true));
      } catch { onWelcome(false); }
    })(),
  ]);
}

// The claim tokens this browser holds (docs/wallet.md, Faucet): a sign-in
// with a provider gets one for each of the thirty days from it, and a claim
// spends the day's. Kept per wallet (`owner`, its identity) and issuer, so another
// wallet or another faucet starts with none; a restored wallet fetches its
// own again (`restore` below). `last` is the last day a sign-in covers:
// until it is past, signing in with that provider again gets nothing new.
export function createTokenStore({ storage, key = "glass_faucet_tokens" }) {
  const read = (owner, issuer) => {
    try {
      const kept = JSON.parse(storage.getItem(key));
      if (kept?.owner === owner && kept?.issuer === issuer && kept.held && typeof kept.held === "object") return kept.held;
    } catch {}
    return {};
  };
  const write = (owner, issuer, held) => storage.setItem(key, JSON.stringify({ owner, issuer, held }));
  return {
    // Keep the tokens a sign-in with `provider` got, from `today` on.
    save(owner, issuer, provider, tokens, today) {
      const held = read(owner, issuer);
      const earlier = held[provider];
      held[provider] = {
        last: Math.max(...tokens.map(t => t.day)),
        tokens: tokens.filter(t => t.day >= today && !(earlier?.claimed >= t.day)),
        claimed: earlier?.claimed,
      };
      write(owner, issuer, held);
    },
    // A token for `today`, with the provider it came from.
    today(owner, issuer, today) {
      for (const [provider, entry] of Object.entries(read(owner, issuer))) {
        const token = entry.tokens?.find(t => t.day === today)?.token;
        if (token) return { provider, token };
      }
      return null;
    },
    // `today`'s token of `provider` is spent: drop it and any older.
    spend(owner, issuer, provider, today) {
      const held = read(owner, issuer);
      if (!held[provider]) return;
      held[provider].tokens = held[provider].tokens.filter(t => t.day > today);
      held[provider].claimed = today;
      write(owner, issuer, held);
    },
    // The faucet does not know `provider`'s tokens: forget them.
    drop(owner, issuer, provider) {
      const held = read(owner, issuer);
      delete held[provider];
      write(owner, issuer, held);
    },
    // Whether a sign-in with `provider` still covers `today`.
    covers(owner, issuer, provider, today) {
      return read(owner, issuer)[provider]?.last >= today;
    },
    // Whether the faucet was asked today for tokens `provider` has on
    // record for this wallet, and note that it now is.
    asked(owner, issuer, provider, today) {
      let kept = {};
      try { kept = JSON.parse(storage.getItem(`${key}_asked`)) ?? {}; } catch {}
      const id = `${owner} ${issuer} ${provider}`;
      if (kept[id] === today) return true;
      storage.setItem(`${key}_asked`, JSON.stringify({ [id]: today, ...Object.fromEntries(Object.entries(kept).filter(([, day]) => day === today)) }));
      return false;
    },
  };
}

const REDEEMED = {
  paid: { title: "Coins on the way", description: "They show here once the faucet's payment lands." },
  spent: { title: "Already claimed today", description: "Today's coins were claimed already. Come back tomorrow.", error: true },
  token: { title: "Sign in again", description: "The faucet no longer accepts this wallet's claim for today. Choose a sign-in from Get coins.", error: true },
  request: { title: "Could not get coins", description: "The faucet could not pay this wallet's request.", error: true },
  empty: { title: "The faucet is empty", description: "It has too few coins left to pay you. Today's claim is kept for when it is refilled.", error: true },
  busy: { title: "The faucet is busy", description: "Try again in a minute.", error: true },
  failed: { title: "Could not get coins", description: "The payment failed. Try again.", error: true },
};

async function faucetStatus(faucet) {
  const res = await fetch(`${faucet.replace(/\/$/, "")}/status`, { signal: AbortSignal.timeout(8000) });
  if (!res.ok) throw new Error("The faucet is unavailable. Try again after it reconnects.");
  const status = await res.json();
  if (typeof status?.issuer !== "string" || !Number.isInteger(status.today) || !Array.isArray(status.token_keys) || !status.token_keys.length) {
    throw new Error("This faucet does not offer sign-in claims.");
  }
  return status;
}

// The days a sign-in made now covers: today's key and those after it. The
// faucet also publishes the days before, for `fetchTokens`.
const period = status => status.token_keys.filter(key => key.day >= status.today);

const post = (url, body) => fetch(url, {
  method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify(body),
  // A claim may wait two minutes for the faucet's last payout to land.
  signal: AbortSignal.timeout(150_000),
});

// One shared in-flight guard covers welcome, sign-in and claim actions. The
// wallet's saved request is reused; admission and payment decisions stay on
// the server. `tokens` is the wallet's side of the claim tokens
// (`{ owner, requests, finish }`, client-wallet.js) and `store` where they
// are kept; `onTokens` is told whenever what is kept may have changed.
// `session` (the tab's sessionStorage) and `origin` (the app's own) are for
// the private sign-in, which leaves this page and comes back to /private/.
// `prove` proves a returned sign-in in the background (private-prover.js),
// and `onProof` is handed the proof once made. Every notice of a private
// sign-in is marked `private`, for the app to offer Find out more with it.
export function createFaucetActions({ request, submit, onBusy, onResult, onUnavailable = () => {}, faucet, navigate, tokens, store, onTokens = () => {}, session, origin, prove, onProof = () => {} }) {
  let busy = false;
  const tell = onResult;
  const base = () => faucet.replace(/\/$/, "");
  // Fetch the tokens a sign-in with `provider` put on record for this
  // wallet, and keep them; false if the faucet has none on record. The
  // wallet asks with a request for every day the faucet publishes, since a
  // wallet restored here does not know when its sign-in was, and the faucet
  // answers the thirty in a row it has on record, saying where they start.
  const fetchTokens = async (owner, status, provider) => {
    const slot = slotOf(provider);
    const asked = await tokens.requests(status.issuer, slot, status.token_keys);
    const res = await post(`${base()}/tokens`, { tokens: asked, first: status.token_keys[0].day });
    if (res.status === 404) return false;
    if (!res.ok) throw new Error("The faucet is unavailable. Try again after it reconnects.");
    const { start, tokens: answered } = await res.json();
    const days = status.token_keys.filter(key => key.day >= start && key.day < start + 30);
    // Fails if the faucet signed with other keys than it published.
    const mine = await tokens.finish(status.issuer, slot, days, answered);
    store.save(owner, status.issuer, slot, mine, status.today);
    return true;
  };
  // Spend today's token, if one is kept, on this wallet's request.
  const redeem = async (owner, status, onResult = tell) => {
    const held = store.today(owner, status.issuer, status.today);
    if (!held) return onResult({ title: "Nothing to claim today", description: "Choose a sign-in from Get coins.", error: true });
    const res = await post(`${base()}/redeem`, { token: held.token, request: await request() });
    const outcome = (await res.json().catch(() => null))?.outcome;
    if (outcome === "paid" || outcome === "spent") store.spend(owner, status.issuer, held.provider, status.today);
    if (outcome === "token") store.drop(owner, status.issuer, held.provider);
    onResult(REDEEMED[outcome] ?? REDEEMED.failed);
  };
  // What Get coins offers this wallet now: whether a claim is ready, and
  // the providers a sign-in would get new tokens from.
  const view = async (status, providers) => {
    if (!tokens || !store || typeof status?.issuer !== "string") return { claimable: false, signable: providers };
    const owner = await tokens.owner();
    return {
      claimable: Boolean(store.today(owner, status.issuer, status.today)),
      signable: providers.filter(provider => !store.covers(owner, status.issuer, slotOf(provider), status.today)),
    };
  };
  const run = async operation => {
    if (busy) return;
    busy = true;
    onBusy(true);
    try { await operation(); }
    finally { busy = false; onBusy(false); }
  };
  return {
    welcome: () => run(async () => {
      onResult(null);
      try {
        const status = await submit(await request());
        // Re-delivery of a delivered proof is silent: Activity already shows it.
        if (status === "redelivering") return onResult(null);
        const results = {
          new: { title: "Welcome payment queued", description: "The faucet has queued your first welcome payment. Coins appear in your balance once the payment completes and its proof arrives." },
          pending: { title: "Welcome payment pending", description: "Your welcome payment is already under way. No additional payment was created. Coins appear once the payment completes and its proof arrives." },
        };
        onResult(results[status] ?? { title: "Coin request accepted", description: "The faucet did not report a payment status. Delivery is not confirmed." });
      } catch (error) {
        if (error?.permanent) onUnavailable(error.reason);
        onResult({ title: "Could not get coins", description: error?.message || "Try Get coins again.", error: true });
      }
    }),
    // Sign in with `provider` for the next thirty days' tokens. The faucet is sent
    // the wallet's blinded token requests and no address.
    signIn: provider => run(async () => {
      try {
        if (!PROVIDERS.has(provider) && provider !== PRIVATE_GOOGLE) throw new Error("This sign-in provider is unavailable.");
        onResult({ title: "Opening sign-in…" });
        const status = await faucetStatus(faucet);
        const asked = await tokens.requests(status.issuer, slotOf(provider), period(status));
        if (provider !== PRIVATE_GOOGLE) return navigate(`${base()}/login/${provider}?tokens=${asked}&first=${status.today}`);
        // Private: the browser signs in to Google itself, with a nonce the
        // faucet issues for these token requests, and Google returns the
        // signed token to /private/ in the URL fragment, where it is proved.
        // The faucet is sent the proof, never the token or the account.
        const google = status.private_google;
        if (!google || !session || !origin) throw new Error("This sign-in provider is unavailable.");
        const res = await post(`${base()}/private/google/nonce`, { tokens: asked, first: status.today });
        if (!res.ok) throw new Error("The faucet could not start the sign-in. Try again.");
        const { nonce, expiry } = await res.json();
        session.setItem(PRIVATE_PENDING, JSON.stringify({ keys: google.keys_url, tokens: asked, first: status.today, nonce, expiry }));
        const url = new URL(google.auth_url);
        // `id_token` alone: no access token, no code, nothing a server could
        // exchange. Scope `openid` keeps the token to the account's id.
        url.search = new URLSearchParams({ client_id: google.client_id, response_type: "id_token", scope: "openid",
          redirect_uri: `${origin}/private/`, nonce, prompt: "select_account" });
        navigate(url.toString());
      } catch (error) {
        onResult({ title: "Could not start sign-in", description: error?.message || "Choose the provider again from Get coins.", error: true });
      }
    }),
    // Back from a sign-in with `provider`: fetch the period's tokens and
    // claim today's at once.
    resume: provider => run(async () => {
      try {
        if (!PROVIDERS.has(provider) && provider !== PRIVATE_GOOGLE) throw new Error("This sign-in provider is unavailable.");
        onResult({ title: "Getting coins…" });
        const [owner, status] = [await tokens.owner(), await faucetStatus(faucet)];
        if (!(await fetchTokens(owner, status, provider))) throw new Error("The sign-in did not complete. Choose the provider again from Get coins.");
        await redeem(owner, status);
      } catch (error) {
        onResult({ title: "Could not get coins", description: error?.message || "Choose the provider again from Get coins.", error: true });
      } finally { onTokens(); }
    }),
    // Back from Google with a private sign-in (/private/ left its fragment
    // in the tab's session): prove it in the background, with the wallet in
    // view, send the faucet the proof, then fetch the tokens and claim as
    // after any sign-in. The token is held in memory for the proof only.
    provePrivate: () => run(async () => {
      const onResult = result => tell(result && { ...result, private: true });
      const failed = (reason, extra) => onResult({ title: "Could not sign in", description: "Try again from Get coins.", ...PRIVATE_FAILED[reason], ...extra, error: true });
      try {
        const take = key => { const value = session?.getItem(key); session?.removeItem(key); return value; };
        const fragment = new URLSearchParams(take(PRIVATE_RETURNED) ?? "");
        const pending = JSON.parse(take(PRIVATE_PENDING) ?? "null");
        const jwt = fragment.get("id_token");
        if (fragment.get("error")) return failed("denied");
        if (!jwt || !pending || !prove) return failed("expired");
        onResult({ title: "Proving your sign-in…", description: "This happens in your browser and can take up to a minute on a phone. Keep this page open." });
        let proved;
        try { proved = await prove({ jwt, nonce: pending.nonce, keys: pending.keys }); }
        catch (error) { return failed(error?.reason); }
        onProof(proved);
        onResult({ title: "Getting coins…" });
        const res = await post(`${base()}/private/google/join`, { tokens: pending.tokens, first: pending.first, expiry: pending.expiry, ...proved });
        const answer = await res.json().catch(() => null);
        if (answer?.outcome === "claimed") {
          const days = Math.max(1, Math.ceil((answer.next * 1000 - Date.now()) / 86_400_000));
          return failed("claimed", { title: "This account is claiming in another wallet", description: `Its coins go to the wallet it signed in from, for thirty days from then. It can sign in from this one in ${days === 1 ? "a day" : `${days} days`}.` });
        }
        if (answer?.outcome !== "issued") return failed(answer?.outcome);
        const [owner, status] = [await tokens.owner(), await faucetStatus(faucet)];
        if (!(await fetchTokens(owner, status, PRIVATE_GOOGLE))) return failed("expired");
        await redeem(owner, status, onResult);
      } catch (error) {
        onResult({ title: "Could not get coins", description: error?.message || "Try again from Get coins.", error: true });
      } finally { onTokens(); }
    }),
    // Claim today's coins with a token already kept: no sign-in.
    claim: () => run(async () => {
      try {
        onResult(null);
        await redeem(await tokens.owner(), await faucetStatus(faucet));
      } catch (error) {
        onResult({ title: "Could not get coins", description: error?.message || "Try Get coins again.", error: true });
      } finally { onTokens(); }
    }),
    // Fetch again the tokens this wallet's earlier sign-ins put on record,
    // for a wallet restored here: quiet, outside the busy guard, and asked
    // of the faucet once a day at most.
    restore: async (status, providers) => {
      if (!tokens || !store || typeof status?.issuer !== "string") return;
      try {
        const owner = await tokens.owner();
        for (const provider of new Set(providers.map(slotOf))) {
          if (store.covers(owner, status.issuer, provider, status.today)) continue;
          if (!store.asked(owner, status.issuer, provider, status.today)) await fetchTokens(owner, status, provider);
        }
      } catch {} finally { onTokens(); }
    },
    view,
  };
}

export function createGetCoinsAction(options) {
  return createFaucetActions(options).welcome;
}
