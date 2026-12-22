import { isFaucetProvider } from "./faucet-providers.js";
const PAYMENT_STATUSES = new Set(["new", "pending", "redelivering"]);
const MAX_PAYMENT_COINS = 10_000;

// Optional admission metadata never proves receipt. Unknown/malformed target
// lists stay absent: an empty trusted list and an unknown list differ.
export function faucetReceipt(value) {
  const source = typeof value === "string" ? { payment_status: value } : value;
  const receipt = {};
  if (!source || typeof source !== "object" || Array.isArray(source)) return receipt;
  if (PAYMENT_STATUSES.has(source.payment_status)) receipt.payment_status = source.payment_status;
  if (Array.isArray(source.payment_coins) && source.payment_coins.length <= MAX_PAYMENT_COINS
    && source.payment_coins.every((coin) => typeof coin === "string" && /^[0-9a-f]{64}$/i.test(coin))) {
    receipt.payment_coins = [...new Set(source.payment_coins.map((coin) => coin.toLowerCase()))];
  }
  return receipt;
}

// The server makes each client only so many challenges at a time, and
// answers one asking faster `busy` with the seconds to wait (the server's create-handler.js):
// wait them and ask again, up to BUSY_TRIES times.
const BUSY_TRIES = 10;
export async function busyRetry(ask) {
  for (let tries = 0; ; tries++) {
    const answered = await ask();
    const { res, answer } = answered;
    if (res.status !== 429 || answer?.error !== "busy" || tries >= BUSY_TRIES) return answered;
    const seconds = Math.min(60, Math.max(1, Number(answer.retry_after) || 1));
    await new Promise((resolve) => setTimeout(resolve, seconds * 1000));
  }
}

// Reading exact sender history neither admits another payment nor asks for
// proof redelivery. The public proxy requires its own captcha; inject the
// existing worker solver so this helper does not depend on browser setup.
// An older server can lack this additive endpoint. The answer: the exact
// coins paid (`payment_coins`, left out when unknown or malformed) and,
// where the faucet says so, whether the welcome is `queued` now (an older
// faucet does not).
export async function readFaucetStatus(request, url = "/welcome-status", solveChallenge) {
  const lookup = async (solved) => {
    const { res, answer } = await busyRetry(async () => {
      const res = await fetch(url, {
        method: "POST", headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ ...solved, request }), cache: "no-store", signal: AbortSignal.timeout(8000),
      });
      return { res, answer: res.status === 429 ? await res.json().catch(() => null) : null };
    });
    if (!res.ok) throw new Error("Could not check the faucet payment. Retry welcome when the faucet status service is available.");
    return answer ?? res.json();
  };
  let answer = await lookup();
  if (answer?.challenge) {
    if (typeof solveChallenge !== "function") throw new Error("Could not verify the faucet lookup challenge. Retry welcome to reconcile its proof.");
    answer = await lookup(await solveChallenge(answer.challenge));
    if (answer?.challenge) throw new Error("Could not verify the faucet lookup challenge. Retry welcome to reconcile its proof.");
  }
  const { payment_coins } = faucetReceipt(answer);
  return { ...(payment_coins ? { payment_coins } : {}), ...(typeof answer?.queued === "boolean" ? { queued: answer.queued } : {}) };
}

// The exact coins paid to `request`, through [`readFaucetStatus`]; throws
// when the faucet names none.
export async function inspectFaucetPayment(request, url = "/welcome-status", solveChallenge) {
  const { payment_coins } = await readFaucetStatus(request, url, solveChallenge);
  if (!payment_coins?.length) throw new Error("The faucet did not identify this payment. Retry welcome to reconcile its proof.");
  return payment_coins;
}

// Discover login and welcome support independently. A missing captcha endpoint
// must not hide configured login providers, and a status failure must not gate
// idempotent welcome recovery on balance or queue capacity. `onAmounts` hears
// what the faucet says it pays, `{ welcome, claim, first }`, where it says
// (`claim` null while it pays no daily claims), and `onFaucet` its whole
// status, which the claim tokens are read from.
export async function discoverFaucetActions({ faucet, retry, onProviders, onProvidersError = () => onProviders([]), onWelcome, onAmounts = () => {}, onFaucet = () => {} }) {
  await Promise.all([
    (async () => {
      if (!faucet) return onProviders([]);
      try {
        const res = await fetch(`${faucet}/status`, { signal: AbortSignal.timeout(8000) });
        if (!res.ok) throw new Error();
        const status = await res.json();
        onProviders(Array.isArray(status?.providers) ? [...new Set(status.providers.filter(isFaucetProvider))] : []);
        const amount = value => (Number.isSafeInteger(value) && value > 0 ? value : null);
        onAmounts({ welcome: amount(status?.welcome_amount), claim: dailyClaimsOff(status) ? null : amount(status?.amount), first: amount(status?.first_amount) });
        onFaucet(status);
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

// The day the faucet lists its first tokens' key under.
export const FIRST = 0;

// Whether the faucet's `status` says it pays no day's tokens now: first
// claims and sign-ins go on, and day tokens are kept for when it pays them
// again. A faucet that does not say pays them.
export const dailyClaimsOff = status => status?.daily_claims === false;

// The claim tokens this browser holds (docs/wallet.md, Faucet). The faucet
// pays claims during a campaign of a fixed run of days: a sign-in with a
// provider gets a first token, good on any of them, and one for each day
// after the sign-in, and a claim spends one. Kept per wallet (`owner`, its
// identity) and issuer, so another wallet or another faucet starts with
// none; a restored wallet fetches its own again (`restore` below).
// A sign-in is kept with the window it was for (`windowOf`): `campaign`, its
// first day, and `key`, the key the faucet signs first tokens with in it.
// While that window runs, signing in with that provider again gets nothing
// new. The key tells apart two windows with the same first day, as when the
// faucet's `campaign_days` changes: it makes new keys and enrolments then,
// and a sign-in kept for the old ones is not this window's. Methods taking
// a `window` also take a bare first day, for a window with no key named.
// A window also names its day-key `epoch` (the faucet's `day_key_epoch`, 0
// where it says none, as for an entry kept before epochs). Raising it voids
// the day tokens the faucet issued and keeps its enrolments and first key:
// an entry of the same window and another epoch is not a sign-in for it
// (`covers` is false, so sign-in is offered again), its day tokens are never
// offered, and its unspent first token, still good, stays claimable and is
// carried over by the new epoch's answer, which brings no first token.
export function createTokenStore({ storage, key = "glass_faucet_tokens" }) {
  const windowed = window => (window !== null && typeof window === "object" ? window : { start: window, key: undefined });
  const epochOf = value => (Number.isSafeInteger(value?.epoch) && value.epoch > 0 ? value.epoch : 0);
  // The same window, at any epoch.
  const same = (entry, window) => entry?.campaign === windowed(window).start && entry?.key === windowed(window).key;
  // The same window at its epoch.
  const of = (entry, window) => same(entry, window) && epochOf(entry) === epochOf(windowed(window));
  const read = (owner, issuer) => {
    try {
      const kept = JSON.parse(storage.getItem(key));
      if (kept?.owner === owner && kept?.issuer === issuer && kept.held && typeof kept.held === "object") return kept.held;
    } catch {}
    return {};
  };
  const write = (owner, issuer, held) => storage.setItem(key, JSON.stringify({ owner, issuer, held }));
  // What an answer of "none on record" is noted under: the wallet, faucet
  // and provider, and the window's first-token key where there is one.
  const askedId = (owner, issuer, provider, window) => {
    const signing = windowed(window ?? null).key;
    const epoch = epochOf(windowed(window ?? null));
    return `${owner} ${issuer} ${provider}${signing === undefined || signing === null ? "" : ` ${signing}`}${epoch ? ` epoch ${epoch}` : ""}`;
  };
  return {
    // Keep the tokens a sign-in with `provider` got for `window`: the
    // first, unless spent, and those from `today`, the faucet's day in the
    // status they were asked under. `asked` is when they were asked for
    // (milliseconds since the epoch). An answer that comes late, after
    // another tab kept another window's tokens asked for later, leaves
    // those alone. Windows are ordered by when they were asked for, not by
    // their first days: the faucet answers with one key set until it moves
    // to the next, so the answer asked for later is the window under way,
    // even one whose first day is earlier (a longer `campaign_days` can
    // move the window's start back) or the same. "Later" is the faucet's
    // day first, then `asked` within a day, so two answers asked in the
    // same millisecond either side of midnight are still ordered. Two asked
    // on the same day in the same millisecond, across a change of keys,
    // cannot be: the one kept stays, and the next restore, which finds it
    // is not the window under way, fetches that window's again. An answer
    // of the same window at another epoch replaces the day tokens kept and
    // carries over the first token (or that it was spent), since an answer
    // at a raised epoch brings none; one of an earlier epoch than what is
    // kept is not kept. Whether the answer was kept.
    save(owner, issuer, provider, tokens, today, window, asked = Date.now()) {
      const { start, key: signing } = windowed(window);
      const epoch = epochOf(windowed(window));
      const held = read(owner, issuer);
      const kept = held[provider];
      const later = today > (kept?.day ?? -Infinity) || (today === kept?.day && asked > (kept?.asked ?? 0));
      if (kept && !same(kept, window) && !later) return false;
      if (same(kept, window) && epochOf(kept) > epoch) return false;
      const earlier = same(kept, window) ? kept : null;
      // An answer without a first token (a renewed sign-in's) keeps the one
      // kept for the window, if it is unspent.
      const first = tokens.find(t => t.day === FIRST) ?? earlier?.tokens?.find(t => t.day === FIRST);
      held[provider] = {
        campaign: start,
        ...(signing === undefined ? {} : { key: signing }),
        ...(epoch ? { epoch } : {}),
        day: Math.max(today, earlier?.day ?? today),
        asked: Math.max(asked, earlier?.asked ?? 0),
        tokens: [
          ...(first && !earlier?.first ? [first] : []),
          ...tokens.filter(t => t.day !== FIRST && t.day >= today && !(earlier?.claimed >= t.day)),
        ],
        claimed: earlier?.claimed,
        first: earlier?.first,
      };
      write(owner, issuer, held);
      return true;
    },
    // A token to claim with on `today`, with the provider it came from and
    // the day it is for: a first token before the day's own, of the
    // provider `only` if one is named. Only tokens
    // of `window`: another window's are signed with keys the faucet no
    // longer has. A day's token only of `window`'s epoch, the first token
    // of any.
    today(owner, issuer, today, window, only = null) {
      const entries = Object.entries(read(owner, issuer))
        .filter(([provider, entry]) => same(entry, window) && (only === null || provider === only));
      for (const day of [FIRST, today]) {
        for (const [provider, entry] of entries) {
          if (day !== FIRST && !of(entry, window)) continue;
          const token = entry.tokens?.find(t => t.day === day)?.token;
          if (token) return { provider, token, day };
        }
      }
      return null;
    },
    // `provider`'s token of `window` for `day` is spent on `today`: drop
    // it, and any day's token now past.
    spend(owner, issuer, provider, day, today, window) {
      const held = read(owner, issuer);
      const entry = held[provider];
      // Nothing of this wallet's is kept for that window: perhaps another
      // wallet's is, or another tab kept the next window's, and an answer
      // that comes late for this one must leave that alone. A first token
      // kept from an earlier epoch is still this window's.
      if (!same(entry, window)) return;
      if (day === FIRST) entry.first = true;
      else entry.claimed = day;
      entry.tokens = entry.tokens.filter(t => (t.day === FIRST ? day !== FIRST : t.day >= today && t.day !== day));
      write(owner, issuer, held);
    },
    // The faucet does not know `provider`'s tokens of `window`: forget
    // them.
    drop(owner, issuer, provider, window) {
      const held = read(owner, issuer);
      // As for `spend`: only what is kept for this wallet and window is
      // touched. Since one wallet's tokens are kept at a time, writing here
      // for a wallet that has none would erase whichever wallet's are.
      if (!same(held[provider], window)) return;
      delete held[provider];
      write(owner, issuer, held);
    },
    // Whether a sign-in with `provider` was made for `window`, at its
    // epoch.
    covers(owner, issuer, provider, window) {
      return of(read(owner, issuer)[provider], window);
    },
    // Whether a sign-in with `provider` was made for `window` at an earlier
    // epoch: its day tokens are void, and signing in again renews them.
    stale(owner, issuer, provider, window) {
      const entry = read(owner, issuer)[provider];
      return same(entry, window) && epochOf(entry) < epochOf(windowed(window));
    },
    // Whether the faucet answered today that it has no tokens of
    // `provider` on record for this wallet under `window`'s keys. An answer
    // under other keys (the faucet changed them today) does not count.
    asked(owner, issuer, provider, today, window) {
      let kept = {};
      try { kept = JSON.parse(storage.getItem(`${key}_asked`)) ?? {}; } catch {}
      return kept[askedId(owner, issuer, provider, window)] === today;
    },
    // The faucet answered: it need not be asked again today under the same
    // keys. Not noted for a request that never got an answer, which may be
    // tried again.
    answered(owner, issuer, provider, today, window) {
      let kept = {};
      try { kept = JSON.parse(storage.getItem(`${key}_asked`)) ?? {}; } catch {}
      const id = askedId(owner, issuer, provider, window);
      storage.setItem(`${key}_asked`, JSON.stringify({ ...Object.fromEntries(Object.entries(kept).filter(([, day]) => day === today)), [id]: today }));
    },
  };
}

const REDEEMED = {
  paid: { title: "Coins on the way", description: "Check Activity in the receiving wallet once the payment lands." },
  spent: { title: "Already claimed", description: "These coins were claimed already. Come back tomorrow.", error: true },
  pending: { title: "Claim under way", description: "The faucet is still paying this claim. If the coins do not show in Activity in a few minutes, claim again.", error: true },
  token: { title: "Could not get coins", description: "The faucet has restarted and no longer accepts this sign-in. Sign in again to claim.", error: true },
  request: { title: "Could not get coins", description: "The faucet could not pay this wallet's request.", error: true },
  empty: { title: "The faucet is empty", description: "It has too few coins left to pay you. The claim is kept for when it is refilled.", error: true },
  busy: { title: "The faucet is busy", description: "Try again in a minute.", error: true },
  failed: { title: "Could not get coins", description: "The payment failed. Try again.", error: true },
  // A sign-in that renewed one made before the faucet raised its day-key
  // epoch: it brings day tokens alone, the first claim having been made.
  renewed: { title: "Signed in again", description: "Daily coins are yours to claim again from tomorrow." },
  first: { title: "Already claimed", description: "This sign-in's first claim was made already. If that was not to this address, nothing was paid here.", error: true },
  // A day's token while the faucet pays no daily claims, to a client whose
  // status said it did: the token is not spent, and is kept.
  paused: { title: "Daily coins are paused", description: "The faucet is not paying daily coins now. Your claim is kept.", error: true },
};

// Whether a faucet's `status` offers sign-in claims at all: an issuer, a
// day, and the keys its tokens are signed with.
export const offersSignInClaims = status => typeof status?.issuer === "string" && Number.isInteger(status.today)
  && Array.isArray(status.token_keys) && status.token_keys.length > 0;

async function faucetStatus(faucet) {
  const res = await fetch(`${faucet.replace(/\/$/, "")}/status`, { signal: AbortSignal.timeout(8000) });
  if (!res.ok) throw new Error("The faucet is unavailable. Try again after it reconnects.");
  const status = await res.json();
  if (!offersSignInClaims(status)) throw new Error("This faucet does not offer sign-in claims.");
  return status;
}

// The keys of the tokens a sign-in on `day` gets: the first tokens' and
// those of the days after it.
const signedIn = (status, day) => status.token_keys.filter(key => key.day === FIRST || key.day > day);

// The campaign's first day, if `status` says one is running today.
export const running = status => {
  const { start, days } = status?.campaign ?? {};
  return Number.isInteger(start) && status.today >= start && status.today < start + days ? start : null;
};

// The key the faucet signs first tokens with, as `status` lists it.
const firstKey = status => status?.token_keys?.find(key => key.day === FIRST)?.key ?? null;

// The window `status` is for, as the token store keeps sign-ins under it:
// its first day, its first tokens' key and its day-key epoch (0 where the
// faucet names none). `null` outside a campaign, or, with `runs` false,
// without one.
export const windowOf = (status, runs = true) => {
  const start = runs ? running(status) : status?.campaign?.start;
  const epoch = Number.isSafeInteger(status?.day_key_epoch) && status.day_key_epoch > 0 ? status.day_key_epoch : 0;
  return Number.isInteger(start) ? { start, key: firstKey(status), epoch } : null;
};

const post = (url, body, timeout = 150_000) => fetch(url, {
  method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify(body),
  // A claim may wait two minutes for the faucet's last payout to land.
  signal: AbortSignal.timeout(timeout),
});

// One shared in-flight guard covers welcome, sign-in and claim actions. The wallet's
// saved request is reused; admission and payment decisions stay on the server.
// `onStatus` hears the faucet's own word for an accepted welcome ("new",
// "pending", "redelivering", or none from an older server), followed by
// sanitized receipt metadata, including exact target coins where supplied.
// Callback saves finish before this action releases its guard. A failed save
// after admission rejects without describing the accepted request as refused.
// `onPaid` hears that a claim's payment was accepted, and `onAnswer` what
// became of a claim: the faucet's own word where it gave one, or "spent"
// for a sign-in's first claim whose token was gone already. `tokens` is the
// wallet's side of the claim tokens (`{ owner, requests, finish }`,
// client-wallet.js) and `store` where they are kept; `onTokens` is told
// whenever what is kept may have changed.
// `namesOptIn`: the sign-in was launched by a wallet on a network with a
// tip service, so an X sign-in asks the faucet (`names=1`) to issue a names
// code for the account with its return, for the faucet page to offer the
// wallet (`faucetNamesReturn`, tips.js). The flag grants nothing: the code
// binds nothing until the wallet registers it with its own signature.
export function signInUrl(base, provider, asked, today, namesOptIn = false) {
  return `${base}/login/${provider}?tokens=${asked}&first=${today}${namesOptIn && provider === "x" ? "&names=1" : ""}`;
}

export function createFaucetActions({ request, submit, onBusy, onResult, onStatus = () => {}, onUnavailable = () => {}, faucet, navigate, tokens, store, onTokens = () => {}, onPaid = () => {}, onAnswer = () => {}, namesOptIn = false }) {
  let busy = false;
  const base = () => faucet.replace(/\/$/, "");
  // Fetch the tokens a sign-in with `provider` put on record for this
  // wallet, and keep them; false if the faucet has none on record. The
  // wallet asks with a request for every key the faucet publishes, since a
  // wallet restored here does not know when its sign-in was, and the faucet
  // answers those of the sign-in it has on record, saying which day it was.
  // A sign-in renewed at a raised day-key epoch is answered with its day
  // tokens alone (`first: false`) when its first token was signed before;
  // one whose first token never was is answered in full.
  // Sign-ins whose answer said it renewed an earlier one, until told.
  const renewals = new Set();
  const fetchTokens = async (owner, status, provider, timeout) => {
    const asked = await tokens.requests(status.issuer, provider, status.token_keys);
    const at = Date.now();
    const res = await post(`${base()}/tokens`, { tokens: asked }, timeout);
    if (res.status === 404) return false;
    if (!res.ok) throw new Error("The faucet is unavailable. Try again after it reconnects.");
    const { start, tokens: answered, first } = await res.json();
    if (first === false) renewals.add(`${owner} ${provider}`);
    const days = signedIn(status, start).filter(key => first !== false || key.day !== FIRST);
    // A renewal on the campaign's last day has no day tokens: its answer is
    // empty, and keeping it moves what is kept to the new epoch, with the
    // first token kept before. Fails if the faucet signed with other keys
    // than it published.
    const none = first === false && days.length === 0;
    if (none && answered !== "") throw new Error("The faucet's answer could not be read. Try again.");
    const mine = none ? [] : await tokens.finish(status.issuer, provider, days, answered);
    // An answer not kept (another tab kept one it cannot be ordered
    // after) is no answer: nothing is noted, and it is asked again.
    if (!store.save(owner, status.issuer, provider, mine, status.today, windowOf(status, false) ?? {}, at)) {
      throw new Error("The faucet's answer could not be kept. Try again.");
    }
    return true;
  };
  // The token to claim with today, as `store.today` gives it, of `provider`
  // if one is named; none for a day's token while the faucet pays no daily
  // claims. A first token comes before a day's, so a day's means no first
  // is kept. Day tokens stay kept, for when daily claims come back.
  const claimable = (owner, status, window, provider = null) => {
    const kept = store.today(owner, status.issuer, status.today, window, provider);
    return dailyClaimsOff(status) && kept && kept.day !== FIRST ? null : kept;
  };
  // Spend a token of `provider`, if one for today is kept, on this wallet's
  // request. `again` is a claim taken up a second time, after a page that
  // was making it went away: the first try may have paid, or be paying
  // still, and either is the claim made, not a claim refused. `first` is a
  // claim for the sign-in's first token alone, where what holds the tokens
  // is not what is paid and one address must not get another's claim: a
  // day's token is never spent in its place, and a first token spent
  // already is no payment here.
  const redeem = async (owner, status, provider, { again = false, first = false } = {}) => {
    const window = windowOf(status);
    const kept = claimable(owner, status, window, provider);
    // What is taken up again is the sign-in's own claim, its first token.
    // With that spent already the claim was made, and a later day's token
    // that happens to be kept is not spent in its place: that is another
    // claim, for the user to make.
    const held = (again || first) && kept?.day !== FIRST ? null : kept;
    if (!held && again) { await onPaid(); return onResult(REDEEMED.paid); }
    if (!held && first) {
      await onAnswer("spent");
      return onResult(renewals.delete(`${owner} ${provider}`) ? REDEEMED.renewed : REDEEMED.first);
    }
    if (!held && dailyClaimsOff(status)) return onResult({ title: "Nothing to claim", description: "The faucet is not paying daily coins now.", error: true });
    if (!held) return onResult({ title: "Nothing to claim today", description: "Choose a sign-in from the Faucet.", error: true });
    const res = await post(`${base()}/redeem`, { token: held.token, request: await request() });
    const outcome = (await res.json().catch(() => null))?.outcome;
    if (typeof outcome === "string") await onAnswer(outcome);
    if (outcome === "paid" || outcome === "spent") store.spend(owner, status.issuer, held.provider, held.day, status.today, window);
    const made = outcome === "paid" || (again && (outcome === "spent" || outcome === "pending"));
    if (made) await onPaid();
    if (outcome === "token") store.drop(owner, status.issuer, held.provider, window);
    await onResult(made ? REDEEMED.paid : REDEEMED[first && outcome === "spent" ? "first" : outcome] ?? REDEEMED.failed);
  };
  // What the Faucet offers this wallet now: whether a claim is ready, and
  // the providers a sign-in would get new tokens from.
  const view = async (status, providers) => {
    if (!tokens || !store || typeof status?.issuer !== "string") return { claimable: false, first: false, provider: null, signable: providers, tokens: {}, covered: [], renew: [] };
    const owner = await tokens.owner(status);
    const campaign = windowOf(status);
    const held = campaign === null ? null : claimable(owner, status, campaign);
    return {
      claimable: Boolean(held),
      // Whether the claim on offer is the sign-in's first, which pays more,
      // and the sign-in it came from.
      first: held?.day === FIRST,
      provider: held?.provider ?? null,
      // Each sign-in's own claim for today, its first or the day's, and
      // the sign-ins this wallet has used for the campaign: every sign-in
      // has a button of its own, which says where it stands.
      tokens: campaign === null ? {} : Object.fromEntries(providers
        .map(provider => [provider, claimable(owner, status, campaign, provider)])
        .filter(([, kept]) => kept).map(([provider, kept]) => [provider, kept.day === FIRST ? "first" : "day"])),
      covered: campaign === null ? [] : providers.filter(provider => store.covers(owner, status.issuer, provider, campaign)),
      // The sign-ins made for the campaign before the faucet raised its
      // day-key epoch: signing in again keeps their daily coins coming.
      renew: campaign === null ? [] : providers.filter(provider => store.stale(owner, status.issuer, provider, campaign)),
      // Whether this wallet signed in for the campaign under way.
      enrolled: campaign !== null && providers.some(provider => store.covers(owner, status.issuer, provider, campaign)),
      // No sign-in outside the campaign, when today's places are taken, or
      // with a provider already used for it. One made before a raised
      // day-key epoch is renewed in the place it holds, so it is offered
      // again even when none is free.
      signable: campaign === null ? []
        : providers.filter(provider => !store.covers(owner, status.issuer, provider, campaign)
          && (status.places !== 0 || store.stale(owner, status.issuer, provider, campaign))),
      // Whether the faucet pays a day's token now.
      daily: !dailyClaimsOff(status),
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
      await onResult(null);
      let receipt;
      try {
        receipt = faucetReceipt(await submit(await request()));
      } catch (error) {
        try {
          if (error?.permanent) await onUnavailable(error.reason);
        } finally {
          await onResult({ title: "Could not get coins", description: error?.message || "Ask the faucet again.", error: true });
        }
        return;
      }
      const status = receipt.payment_status;
      await onStatus(status, receipt);
      // Recovery is tracked through onStatus; scheduling it does not
      // establish receipt and needs no separate result notice.
      if (status === "redelivering") return onResult(null);
      const results = {
        new: { title: "Welcome payment queued", description: "The faucet has queued your first welcome payment. Coins appear in your balance once the payment completes and its proof arrives." },
        pending: { title: "Welcome payment pending", description: "Your welcome payment is already under way. No additional payment was created. Coins appear once the payment completes and its proof arrives." },
      };
      await onResult(results[status] ?? { title: "Coin request accepted", description: "The faucet did not report a payment status. Delivery is not confirmed." });
    }),
    // Sign in with `provider` for the campaign's tokens. The faucet is sent
    // the wallet's blinded token requests and no address.
    signIn: provider => run(async () => {
      if (isFaucetProvider(provider)) await onResult({ title: "Opening sign-in…" });
      try {
        if (!isFaucetProvider(provider)) throw new Error("This sign-in provider is unavailable.");
        const status = await faucetStatus(faucet);
        if (running(status) === null) throw new Error("The faucet is not taking sign-ins now.");
        const asked = await tokens.requests(status.issuer, provider, signedIn(status, status.today));
        await navigate(signInUrl(base(), provider, asked, status.today, typeof namesOptIn === "function" ? namesOptIn() : namesOptIn));
      } catch (error) {
        await onResult({ title: "Could not start sign-in", description: error?.message || "Choose the sign-in again.", error: true });
      }
    }),
    // Back from a sign-in with `provider`: fetch its tokens and claim the
    // first at once. `again` takes it up where a page that went away left
    // it; `first` claims with nothing but the first token.
    resume: (provider, { again = false, first = false } = {}) => run(async () => {
      try {
        if (!isFaucetProvider(provider)) throw new Error("This sign-in provider is unavailable.");
        await onResult({ title: "Getting coins…", step: "claiming" });
        const status = await faucetStatus(faucet);
        const owner = await tokens.owner(status);
        if (!(await fetchTokens(owner, status, provider))) throw new Error("The sign-in did not complete. Choose the provider again from the Faucet.");
        await redeem(owner, status, provider, { again, first });
      } catch (error) {
        await onResult({ title: "Could not get coins", description: error?.message || "Choose the provider again from the Faucet.", error: true });
      } finally { onTokens(); }
    }),
    // Claim today's coins with a token of `provider` already kept: no
    // sign-in.
    claim: provider => run(async () => {
      try {
        await onResult(null);
        const status = await faucetStatus(faucet);
        await redeem(await tokens.owner(status), status, provider ?? null);
      } catch (error) {
        await onResult({ title: "Could not get coins", description: error?.message || "Ask the Faucet again.", error: true });
      } finally { onTokens(); }
    }),
    // Fetch again the tokens this wallet's earlier sign-ins put on record,
    // for a wallet restored here: quiet, outside the busy guard, and asked
    // of the faucet once a day at most once it has answered. Whether it
    // ran to the end: false when the wallet was not open or the faucet
    // could not be reached, to be tried again. `force` asks even where the
    // faucet answered today that it had none: after a sign-in it does.
    // `timeout` is how long each answer is waited for, in milliseconds.
    restore: async (status, providers, { force = false, timeout } = {}) => {
      if (!tokens || !store || typeof status?.issuer !== "string") return false;
      try {
        const owner = await tokens.owner(status);
        for (const provider of providers) {
          if (windowOf(status) === null || store.covers(owner, status.issuer, provider, windowOf(status))) continue;
          if (!force && store.asked(owner, status.issuer, provider, status.today, windowOf(status))) continue;
          // Throws when the faucet did not answer: then nothing is noted
          // and the next try asks again.
          await fetchTokens(owner, status, provider, timeout);
          store.answered(owner, status.issuer, provider, status.today, windowOf(status));
        }
        return true;
      } catch { return false; } finally { onTokens(); }
    },
    view,
  };
}

export function createGetCoinsAction(options) {
  return createFaucetActions(options).welcome;
}
