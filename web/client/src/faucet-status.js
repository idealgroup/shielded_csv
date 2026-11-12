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

// Only the latest refresh may publish results or finish the loading state.
// A previous status remains visible, but actions need a successful new check.
export function createFaucetRefresher({ onLoading, onUsable, ...options }) {
  let generation = 0;
  const refresh = async () => {
    const current = ++generation;
    const latest = callback => value => {
      if (generation === current) callback(value);
    };
    onLoading(true);
    onUsable(false);
    options.onRetry(false);
    try {
      await refreshFaucet({
        ...options,
        onStatus: latest(value => {
          options.onStatus(value);
          onUsable(true);
        }),
        onRetry: latest(options.onRetry),
        onError: latest(value => {
          options.onError(value);
          onUsable(false);
        }),
      });
    } finally {
      if (generation === current) onLoading(false);
    }
  };
  // Capture the current refresh for messages from a separate pending action.
  // The action still completes, but a newer refresh owns what the user sees.
  refresh.guard = callback => {
    const current = generation;
    return value => {
      if (generation === current) callback(value);
    };
  };
  return refresh;
}
