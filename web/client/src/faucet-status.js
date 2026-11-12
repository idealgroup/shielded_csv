// Refresh independently: retry configuration must never delay or hide logins.
// Callers keep the last successful faucet status while these requests run.
export async function refreshFaucet({ faucet, retry, onStatus, onRetry, onError }) {
  await Promise.all([
    (async () => {
      try {
        const res = await fetch(`${faucet}/status`, { signal: AbortSignal.timeout(8000) });
        if (!res.ok) throw new Error();
        onStatus(await res.json());
      } catch {
        onError("The faucet did not answer");
      }
    })(),
    (async () => {
      try {
        if (!retry) return onRetry(false);
        const res = await fetch(retry, { signal: AbortSignal.timeout(8000) });
        onRetry(Boolean(res.ok && (await res.json()).enabled === true));
      } catch {
        onRetry(false);
      }
    })(),
  ]);
}
