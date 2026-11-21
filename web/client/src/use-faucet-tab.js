import { useEffect, useMemo, useRef, useState } from "react";
import { faucetHasOwnOrigin } from "./faucet-providers.js";
import { createFaucetTab, faucetPageState } from "./faucet-tab.js";

const network = JSON.parse(document.getElementById("network").textContent);

export function useFaucetTab({ scope, onAsk, onDestination, onReturn, ...state }) {
  const live = useRef(null);
  live.current = { scope, onAsk, onDestination, onReturn, state };
  // Only a tab that could not open is "Could not open Faucet"; an ask or a
  // returned sign-in that failed is a failed request.
  const [error, setError] = useState(null);
  const tab = useMemo(() => {
    if (!network.faucet) return null;
    const current = () => {
      if (live.current.scope !== scope) throw new Error("The wallet changed. Open Faucet again.");
      return live.current;
    };
    // No listener or popup is installed until React commits this scope.
    return { create: () => createFaucetTab({
      url: network.faucet_page ?? new URL("/faucet-page", location.href).href,
      faucet: network.faucet,
      scope,
      getState: () => faucetPageState(current().state),
      onDestination: faucetHasOwnOrigin(network) ? provider => current().onDestination(provider) : null,
      onAsk: (options) => current().onAsk(options),
      onReturn: (result) => current().onReturn(result),
      onError: (failure, kind) => {
        if (live.current.scope === scope) setError({ message: failure.message, title: kind === "open" ? "Could not open Faucet" : "Faucet request failed" });
      },
    }), controller: null };
  }, [scope]);
  useEffect(() => {
    setError(null);
    if (!tab) return;
    tab.controller = tab.create();
    return () => { tab.controller.dispose(); tab.controller = null; };
  }, [tab]);
  useEffect(() => { tab?.controller?.publish(); });
  // `direct`: the faucet's page also takes sign-ins without this wallet's tab.
  return { direct: !!network.faucet && faucetHasOwnOrigin(network), open: () => { setError(null); tab?.controller?.open(); }, error: error?.message ?? null, title: error?.title ?? null, dismiss: () => setError(null) };
}
