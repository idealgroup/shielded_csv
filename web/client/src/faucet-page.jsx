import { useEffect, useRef, useState } from "react";
import { createRoot } from "react-dom/client";
import { MotionConfig } from "motion/react";
import { FaucetPane, readFaucetOutcome } from "./faucet.jsx";
import { DirectFaucet } from "./faucet-direct.jsx";
import { FAUCET_PROVIDERS, faucetHasOwnOrigin, isFaucetProvider } from "./faucet-providers.js";
import { connectFaucetPage, relayFaucetCallback } from "./faucet-tab.js";
import { timeAgo } from "./time-ago.js";

// Keep the standalone flow on a faucet origin of its own, where configured.
const network = JSON.parse(document.getElementById("network").textContent);
const directAvailable = window.top === window && faucetHasOwnOrigin(network)
  && new URL(network.faucet).origin === location.origin;

function FaucetPage() {
  const [state, setState] = useState(null);
  const [error, setError] = useState(null);
  const [direct, setDirect] = useState(false);
  const [busy, setBusy] = useState(false);
  const [status, setStatus] = useState("Connecting to your wallet…");
  const bridge = useRef(null);
  useEffect(() => {
    // Read before the relay clears the address. A sign-in the faucet turned
    // away says so here and stays open: a tab that closed by itself would
    // leave nothing to read.
    const outcome = readFaucetOutcome(location.search);
    const refused = outcome?.state === "failed";
    const callback = relayFaucetCallback({ onSaved: ({ provider } = {}) => {
      if (refused) {
        setError(`${isFaucetProvider(provider) ? `${FAUCET_PROVIDERS[provider]} sign-in` : "Sign-in"} did not go through: ${outcome.note}.`);
        setStatus("Nothing was claimed. Close this tab and return to the Faucet tab.");
        return;
      }
      setStatus("Signed in. Return to the Faucet tab to see your coins. You can close this tab.");
      window.close();
    } });
    if (callback) {
      if (refused) setError(`Sign-in did not go through: ${outcome.note}.`);
      setStatus(refused ? "Saving this result to your wallet… Keep the wallet and faucet tabs open." : "Finishing sign-in… Keep the wallet and faucet tabs open.");
      return callback;
    }
    bridge.current = connectFaucetPage({
      faucet: network.faucet,
      walletOrigin: network.faucet_wallet_origin,
      onState: (value) => { setState(value); setStatus(null); },
      onError: setError, onBusy: setBusy,
      onDisconnected: () => {
        setBusy(false);
        setState(null);
        if (directAvailable && !new URLSearchParams(location.hash.slice(1)).has("session")) {
          setDirect(true);
          setStatus(null);
        } else {
          setStatus("Open Faucet from your wallet to receive coins. Keep that wallet tab open while you use the faucet.");
        }
      },
    });
    return () => { bridge.current?.dispose(); bridge.current = null; };
  }, []);
  const ask = (action, provider) => { setError(null); bridge.current?.ask(action, provider); };
  return (
    <main className="mx-auto flex h-svh max-w-[364px] flex-col gap-4 px-4 py-8">
      <h1 className="text-center text-2xl font-semibold">Faucet</h1>
      {direct ? <DirectFaucet network={network} /> :
        <p className="text-center text-[13px]">Coins arrive in your wallet. Keep its tab open.</p>}
      {error && <p role="alert" className="text-center text-[13px] text-red-600 dark:text-red-400">{error}</p>}
      {status && <p role="status" className="text-center text-[13px]">{status}</p>}
      {state && <FaucetPane {...state} busy={state.busy || busy} askedAgo={timeAgo}
        welcomedAgo={state.welcomed ? timeAgo(state.welcomed) : null}
        onWelcome={() => ask("welcome")} onSignIn={(provider) => ask("signin", provider)} onClaim={(provider) => ask("claim", provider)} />}
      <p className="text-center text-[11px]">Experimental, unaudited software. Demo coins have no BTC backing. Use test funds only.</p>
    </main>
  );
}

createRoot(document.getElementById("root")).render(<MotionConfig reducedMotion="user"><FaucetPage /></MotionConfig>);
