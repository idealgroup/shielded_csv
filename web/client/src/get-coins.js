const PROVIDERS = new Set(["github", "google", "x"]);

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
// "pending", "redelivering", or none from an older server).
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
        const status = await submit(await request());
        onStatus(status);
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
    signIn: provider => run(async () => {
      try {
        if (!PROVIDERS.has(provider)) throw new Error("This sign-in provider is unavailable.");
        onResult({ title: "Opening sign-in…" });
        const to = await request();
        navigate(`${faucet.replace(/\/$/, "")}/login/${provider}?request=${encodeURIComponent(to)}`);
      } catch (error) {
        onResult({ title: "Could not start sign-in", description: error?.message || "Choose the provider again from Get coins.", error: true });
      }
    }),
  };
}

export function createGetCoinsAction(options) {
  return createFaucetActions(options).welcome;
}
