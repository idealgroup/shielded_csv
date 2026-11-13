const PROVIDERS = new Set(["github", "google", "x"]);

// Discover login and welcome support independently. A missing captcha endpoint
// must not hide configured login providers, and a status failure must not gate
// idempotent welcome recovery on balance or queue capacity.
export async function discoverFaucetActions({ faucet, retry, onProviders, onProvidersError = () => onProviders([]), onWelcome }) {
  await Promise.all([
    (async () => {
      if (!faucet) return onProviders([]);
      try {
        const res = await fetch(`${faucet}/status`, { signal: AbortSignal.timeout(8000) });
        if (!res.ok) throw new Error();
        const status = await res.json();
        onProviders(Array.isArray(status?.providers) ? [...new Set(status.providers.filter(p => PROVIDERS.has(p)))] : []);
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
export function createFaucetActions({ request, submit, onBusy, onResult, onUnavailable = () => {}, faucet, navigate }) {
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
      onResult({ title: "Requesting coins…" });
      try {
        await submit(await request());
        onResult({ title: "Coin request accepted", description: "Any existing payment is reused. This does not add another welcome." });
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
