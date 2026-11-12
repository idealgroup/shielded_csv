// Get coins: the network's faucet (network.json's `faucet`, the `glass
// faucet` service) pays a fresh request of this wallet once the user has
// signed in with one of its logins, at most once a day per account. The
// login runs on the faucet's pages, which send the browser back here with
// `?faucet=<outcome>`.
import { useState } from "react";
import { Popover } from "./components/interior/popover";
import { PressDepth } from "./components/interior/press-depth";
import { WELCOME_RETRY, retryWelcome as sendWelcomeRetry } from "./captcha.js";
import { createFaucetRefresher } from "./faucet-status.js";
import { FAUCET } from "./client-wallet.js";
import { GetCoinsAction, formatBtc } from "./shell.jsx";

const PROVIDERS = { github: "GitHub", google: "Google", x: "X" };

// The menu of the faucet's logins; `request` resolves to the request a
// claim pays.
export function GetCoins({ request }) {
  const [open, setOpen] = useState(false);
  const [status, setStatus] = useState(null);
  const [error, setError] = useState("");
  const [leaving, setLeaving] = useState(false);
  const [retryEnabled, setRetryEnabled] = useState(false);
  const [notice, setNotice] = useState("");
  const [loading, setLoading] = useState(false);
  const [statusUsable, setStatusUsable] = useState(false);
  const [refreshStatus] = useState(() => createFaucetRefresher({
    faucet: FAUCET,
    retry: WELCOME_RETRY,
    onStatus: setStatus,
    onRetry: setRetryEnabled,
    onError: setError,
    onLoading: setLoading,
    onUsable: setStatusUsable,
  }));
  const load = () => {
    setError("");
    setNotice("");
    return refreshStatus();
  };
  const retryWelcome = async () => {
    if (!statusUsable) return;
    const showNotice = refreshStatus.guard(setNotice);
    const showError = refreshStatus.guard(setError);
    setLeaving(true);
    setError("");
    setNotice("");
    try {
      await sendWelcomeRetry(await request());
      showNotice("Welcome retry accepted for this browser’s saved address.");
    } catch (err) {
      showError(err.message);
    } finally {
      setLeaving(false);
    }
  };
  const signIn = async (provider) => {
    if (!statusUsable) return;
    setLeaving(true);
    try {
      const to = await request();
      location.assign(`${FAUCET}/login/${provider}?request=${encodeURIComponent(to)}`);
    } catch {
      setLeaving(false);
      setError("This wallet could not make a request");
    }
  };
  const canRetryWelcome = retryEnabled && status && !status.providers.length && status.welcome_available;
  const empty = status && status.balance < (!status.providers.length && status.welcome_amount != null ? status.welcome_amount : status.amount);
  return (
    <Popover
      label="Get coins"
      open={open}
      onOpenChange={(next) => {
        setOpen(next);
        if (next) load();
      }}
      side="top"
      align="center"
      className="w-[240px] p-2.5!"
      trigger={<GetCoinsAction />}
    >
      <div className="flex flex-col gap-2">
        <p className="text-[12.5px] leading-snug">
          {error || notice ||
            (!status
              ? "Asking the faucet…"
              : empty
                ? "The faucet is empty"
                : !status.providers.length
                  ? canRetryWelcome ? "Retry this wallet’s missed welcome. This browser reuses its saved address; only that address is protected against repeat payments." : status.welcome_amount != null && !status.welcome_available ? "The faucet has no room for another welcome yet" : "This faucet has no sign-in"
                  : `Sign in to get ${formatBtc(status.amount)}, once a day per account`)}
        </p>
        {(error || (status && !status.providers.length)) && <PressDepth onClick={load} disabled={leaving || loading}>{loading ? "Checking faucet status…" : "Check faucet status"}</PressDepth>}
        {canRetryWelcome && !empty && (
          <PressDepth onClick={retryWelcome} disabled={leaving || !statusUsable}>{leaving ? "Retrying welcome…" : "Retry welcome"}</PressDepth>
        )}
        {status &&
          !empty &&
          status.providers.map((provider) => (
            <PressDepth key={provider} onClick={() => signIn(provider)} disabled={leaving || !statusUsable} wrapperClassName="w-full" className="w-full">
              {PROVIDERS[provider] ?? provider}
            </PressDepth>
          ))}
      </div>
    </Popover>
  );
}

const RESULTS = {
  paid: { title: "Coins on the way", description: "They show here once the faucet's payment lands." },
  empty: { title: "The faucet is empty", description: "It has too few coins left to pay you.", error: true },
  busy: { title: "The faucet is busy", description: "Try again in a minute.", error: true },
  expired: { title: "The sign-in expired", description: "Start it again from Get coins.", error: true },
  denied: { title: "Sign-in cancelled", error: true },
  request: { title: "Could not get coins", description: "The faucet could not pay this wallet's request.", error: true },
  failed: { title: "Could not get coins", description: "The sign-in or the payment failed. Try again.", error: true },
};

function readResult() {
  const params = new URLSearchParams(location.search);
  const outcome = params.get("faucet");
  if (!outcome) return null;
  const next = Number(params.get("next"));
  params.delete("faucet");
  params.delete("next");
  const query = params.toString();
  history.replaceState(null, "", `${location.pathname}${query ? `?${query}` : ""}${location.hash}`);
  if (outcome === "claimed") {
    const hours = Math.max(1, Math.ceil((next * 1000 - Date.now()) / 3_600_000));
    return { title: "Already claimed today", description: `This account can get coins again in ${hours === 1 ? "an hour" : `${hours} hours`}.`, error: true };
  }
  return RESULTS[outcome] ?? RESULTS.failed;
}

// What the faucet sent the browser back with, read as the page loads.
const result = readResult();

// That result, as a banner.
export function useFaucetResult() {
  return useState(result);
}
