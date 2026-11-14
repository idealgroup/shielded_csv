const PROVIDERS = new Set(["github", "google", "x"]);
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

// Discover login and welcome support independently. A missing captcha endpoint
// must not hide configured login providers, and a status failure must not gate
// idempotent welcome recovery on balance or queue capacity. `onAmounts` hears
// what the faucet says it pays, `{ welcome, claim }`, where it says.
export async function discoverFaucetActions({ faucet, retry, onProviders, onProvidersError = () => onProviders([]), onWelcome, onAmounts = () => {} }) {
  await Promise.all([
    (async () => {
      if (!faucet) return onProviders([]);
      try {
        const res = await fetch(`${faucet}/status`, { signal: AbortSignal.timeout(8000) });
        if (!res.ok) throw new Error();
        const status = await res.json();
        onProviders(Array.isArray(status?.providers) ? [...new Set(status.providers.filter(p => PROVIDERS.has(p)))] : []);
        const amount = value => (Number.isSafeInteger(value) && value > 0 ? value : null);
        onAmounts({ welcome: amount(status?.welcome_amount), claim: amount(status?.amount) });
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

// One shared in-flight guard covers welcome and provider actions. The wallet's
// saved request is reused; admission and payment decisions stay on the server.
// `onStatus` hears the faucet's own word for an accepted welcome ("new",
// "pending", "redelivering", or none from an older server), followed by
// sanitized receipt metadata, including exact target coins where supplied.
export function createFaucetActions({ request, submit, onBusy, onResult, onStatus = () => {}, onUnavailable = () => {}, faucet, navigate }) {
  let busy = false;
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
        const receipt = faucetReceipt(await submit(await request()));
        const status = receipt.payment_status;
        onStatus(status, receipt);
        // Recovery is tracked through onStatus; scheduling it does not
        // establish receipt and needs no separate result notice.
        if (status === "redelivering") return onResult(null);
        const results = {
          new: { title: "Welcome payment queued", description: "The faucet has queued your first welcome payment. Coins appear in your balance once the payment completes and its proof arrives." },
          pending: { title: "Welcome payment pending", description: "Your welcome payment is already under way. No additional payment was created. Coins appear once the payment completes and its proof arrives." },
        };
        onResult(results[status] ?? { title: "Coin request accepted", description: "The faucet did not report a payment status. Delivery is not confirmed." });
      } catch (error) {
        if (error?.permanent) onUnavailable(error.reason);
        onResult({ title: "Could not get coins", description: error?.message || "Ask the faucet again.", error: true });
      }
    }),
    signIn: provider => run(async () => {
      try {
        if (!PROVIDERS.has(provider)) throw new Error("This sign-in provider is unavailable.");
        onResult({ title: "Opening sign-in…" });
        const to = await request();
        navigate(`${faucet.replace(/\/$/, "")}/login/${provider}?request=${encodeURIComponent(to)}`);
      } catch (error) {
        onResult({ title: "Could not start sign-in", description: error?.message || "Choose the sign-in again.", error: true });
      }
    }),
  };
}

export function createGetCoinsAction(options) {
  return createFaucetActions(options).welcome;
}
