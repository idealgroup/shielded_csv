import { useEffect, useRef, useState } from "react";
import { createRoot } from "react-dom/client";
import { MotionConfig } from "motion/react";
import { FaucetPane, readFaucetOutcome } from "./faucet.jsx";
import { DirectFaucet } from "./faucet-direct.jsx";
import { FAUCET_PROVIDERS, faucetHasOwnOrigin, isFaucetProvider } from "./faucet-providers.js";
import { connectFaucetPage, relayFaucetCallback } from "./faucet-tab.js";
import { solve } from "./captcha.js";
import { withSignInPass } from "./sign-in-pass.js";
import { FaucetTipOffer } from "./faucet-tip-offer.jsx";
import { faucetNamesReturn, faucetOffer } from "./tips.js";
import { timeAgo } from "./time-ago.js";
import { watchSystemTheme } from "./theme.js";

// Keep the standalone flow on a faucet origin of its own, where configured.
const network = JSON.parse(document.getElementById("network").textContent);
const directAvailable = window.top === window && faucetHasOwnOrigin(network)
  && new URL(network.faucet).origin === location.origin;

// Opened from a wallet, the page shows the direct visitor's form with a
// fresh receiving address of the wallet's filled in, and claims as a direct
// visitor does: the wallet only supplies the address, which stays the user's
// to change, and which no claim of the wallet's own is paid to. What the
// wallet itself still has to ask for stays its own to do, as further
// buttons: its welcome, and the claims of tokens it holds from sign-ins made
// through it. Those wait while the wallet is busy (`locked`).
function WalletDirectForm({ actions, bridge, claims, locked, amount, state }) {
  const [address, setAddress] = useState("");
  useEffect(() => {
    let active = true;
    bridge.current?.destination("direct", result => { if (active && result.address) setAddress(result.address); });
    return () => { active = false; };
  }, [bridge]);
  const own = actions.filter(item => !item.off && (item.id === "welcome" || item.id === "claim" || claims?.tokens?.[item.id]))
    .map(item => ({ id: `wallet-${item.id}`, own: true, off: locked, onClick: () => item.onClick(),
      label: item.id === "welcome" ? item.label : `${item.label} from your wallet` }));
  return <DirectFaucet network={network} address={address} extra={own} walletAmount={amount} launched={{ tipsFull: !!state?.tipsFull }} />;
}

function FaucetPage() {
  const [state, setState] = useState(null);
  const [error, setError] = useState(null);
  const [direct, setDirect] = useState(false);
  const [busy, setBusy] = useState(false);
  const [status, setStatus] = useState("Connecting to your wallet…");
  const bridge = useRef(null);
  // A names sign-in the wallet's own X sign-in returned with (its tab
  // relays it here, `onNames`), offered unless the wallet has no room.
  const [offer, setOffer] = useState(null);
  const shown = useRef(null);
  shown.current = state;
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
      // The sign-in pass, asked of this page's own origin (sign-in-pass.js).
      signInPass: href => withSignInPass(href, { faucet: network.faucet, solve,
        onChecking: () => setStatus("Checking this browser before sign-in…") })
        .finally(() => setStatus(null)),
      onNames: (hash) => {
        // Offered only for a code the faucet's own names service issued,
        // the one this page is configured with: the wallet sends the code
        // to that one alone.
        const names = faucetOffer(faucetNamesReturn(hash), network.names);
        if (names && !shown.current?.tipsFull) setOffer((prev) => (prev?.code === names.code ? prev : names));
      },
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
  const ask = (action, provider, address) => { setError(null); bridge.current?.ask(action, provider, address); };
  return (
    <main className="mx-auto flex h-svh max-w-[364px] flex-col gap-4 px-4 py-8">
      <h1 className="text-center text-2xl font-semibold">Shielded CSV Faucet</h1>
      {direct && <DirectFaucet network={network} />}
      {state && <FaucetPane {...state} busy={state.busy || busy} askedAgo={timeAgo}
        welcomedAgo={state.welcomed ? timeAgo(state.welcomed) : null}
        onWelcome={address => ask("welcome", null, address)}
        onSignIn={(provider, address) => ask("signin", provider, address)}
        onClaim={(provider, address) => ask("claim", provider, address)}
        renderActions={directAvailable ? (actions, locked, amount) => (
          <WalletDirectForm actions={actions} bridge={bridge} claims={state.claims} locked={locked} amount={amount} state={state} />
        ) : undefined} />}
      {!direct && (!directAvailable || !state) &&
        <p className="text-center text-[13px]">Coins arrive in your wallet. Keep its tab open.</p>}
      {error && <p role="alert" className="text-center text-[13px] text-red-600 dark:text-red-400">{error}</p>}
      {status && <p role="status" className="text-center text-[13px]">{status}</p>}
      {offer && <FaucetTipOffer signIn={offer} walletApp={network.faucet_wallet_origin ?? location.origin} onDismiss={() => setOffer(null)} />}
      <p className="text-center text-[11px]">Experimental, unaudited software. Demo coins have no BTC backing. Use test funds only.</p>
    </main>
  );
}

watchSystemTheme();
createRoot(document.getElementById("root")).render(<MotionConfig reducedMotion="user"><FaucetPage /></MotionConfig>);
