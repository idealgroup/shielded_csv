// The unlock step at a bridge whose gate asks for a sign-in
// (withdraw-sign-in.js has its rules and words).

import { useEffect, useRef, useState } from "react";
import { useCopyToClipboard } from "./components/interior/copy-button";
import { FloatingLabelInput } from "./components/interior/floating-label";
import { PressDepth } from "./components/interior/press-depth";
import { isPostAddress, postIntent, postText } from "./withdraw.js";
import { PROVIDER_NAMES, accountRefusal, needsPost, usedUpMessage } from "./withdraw-sign-in.js";

// `back`: how a sign-in came back (`signedInBack`), if one did. `used`:
// whether this wallet's tokens at the gate are all used, for what the step
// is for; `onlyLightning()`: whether some are left for Lightning. `savedPost`: a
// post kept from before. `offered()` gives the accounts the service takes;
// `onSignIn(provider, post)` leaves for the sign-in; `onUnlock(provider,
// post, pass)` gets and keeps the tokens and answers whether any is left;
// `explain(error)` words a failure; `onLeaving`: the user is off to X.
export function SignInUnlock({ gate, code, l1, used = false, onlyLightning = () => false, waiting = false, savedPost = null, back = null, offered, onSignIn, onUnlock, onUnlocked, onLeaving, explain }) {
  const [accounts, setAccounts] = useState(null);
  const [post, setPost] = useState(back?.post ?? savedPost ?? "");
  // The pass a sign-in came back with, for as long as the bridge may take it.
  const [signed, setSigned] = useState(back?.pass ? { provider: back.provider, pass: back.pass } : null);
  const [message, setMessage] = useState(back?.message ?? "");
  const [over, setOver] = useState(false);
  const [usedUp, setUsedUp] = useState(used);
  const [busy, setBusy] = useState("");
  const { copy, status: copied } = useCopyToClipboard();
  const started = useRef(false);

  const unlock = async () => {
    if (needsPost(gate, signed.provider) && !isPostAddress(post)) {
      setMessage("Paste the link to your post on X");
      return;
    }
    setBusy("Unlocking withdrawals");
    setMessage("");
    try {
      if (await onUnlock(signed.provider, post.trim(), signed.pass)) onUnlocked();
      else setUsedUp(true);
    } catch (e) {
      const refused = accountRefusal(e);
      if (refused && !refused.keep) setSigned(null);
      if (refused?.over) setOver(true);
      setMessage(refused?.message ?? explain(e));
    } finally {
      setBusy("");
    }
  };
  const signIn = async (provider) => {
    setBusy(`Opening ${PROVIDER_NAMES[provider]}`);
    setMessage("");
    try {
      onLeaving?.();
      await onSignIn(provider, post.trim());
    } catch (e) {
      setMessage(explain(e));
      setBusy("");
    }
  };

  useEffect(() => {
    // The pass lasts ten minutes, so it is used as soon as it is back.
    if (back?.auto && signed && !started.current) {
      started.current = true;
      unlock();
    }
    let live = true;
    offered().then((found) => live && setAccounts(found));
    // Back from the provider's page without signing in: a browser may show
    // this page as it was left.
    const shown = (event) => event.persisted && setBusy("");
    window.addEventListener("pageshow", shown);
    return () => {
      live = false;
      window.removeEventListener("pageshow", shown);
    };
  }, []);

  if (usedUp) {
    const lightning = onlyLightning();
    return (
      <div className="flex flex-1 flex-col justify-center gap-2 px-1 text-center text-[14px]" role="status">
        <p className="font-semibold">{usedUpMessage(gate, lightning)}</p>
        <p className="text-[12px] leading-snug">
          {waiting ? "There is no other token for this withdrawal. " : ""}
          {lightning
            ? "A Lightning payment that came back can be tried again, but not as a Bitcoin payout. Send to a Lightning address or invoice instead."
            : "Another post or sign-in gives this wallet no more. If a Lightning payment failed, you can try it again once its coins are back. Activity shows what was sent."}
        </p>
      </div>
    );
  }

  const providers = accounts?.providers ?? [];
  const postNeeded = !!signed && needsPost(gate, signed.provider);
  const posting = postNeeded || (!over && providers.some((p) => needsPost(gate, p)));
  const each = gate.tokens === 1 ? "one withdrawal" : `${gate.tokens} withdrawals`;
  return (
    <div className="no-scrollbar flex flex-1 flex-col justify-center gap-3 overflow-y-auto px-1">
      <div className="text-center text-[14px]">
        {signed ? `Signed in with ${PROVIDER_NAMES[signed.provider]}.` : `Sign in to unlock withdrawals. Each account gets ${each}.`}
      </div>
      {posting && (
        <>
          <p className="text-center text-[12px] leading-snug">
            {postNeeded ? "Your" : "With X, post first. The"} post must contain <span className="font-semibold">{code}</span>
            {gate.require?.length ? <> and {gate.require.join(", ")}</> : null}. If this wallet already made one, use its link.
          </p>
          <div className="flex flex-wrap items-center justify-center gap-2">
            <PressDepth disabled={!!busy} onClick={() => {
              onLeaving?.();
              window.open(postIntent(gate, code, l1), "_blank", "noopener");
            }}>
              Post on X
            </PressDepth>
            <PressDepth depth={0} disabled={!!busy} onClick={() => {
              onLeaving?.();
              copy(postText(gate, code, l1));
            }}>
              {copied === "copied" ? "Copied" : copied === "error" ? "Failed" : "Copy text"}
            </PressDepth>
          </div>
          <FloatingLabelInput label="Link to your post" value={post} autoComplete="off" onChange={(value) => { setMessage(""); setPost(value); }} />
        </>
      )}
      {message && <p role="alert" className="text-center text-[12px] leading-snug text-red-600 dark:text-red-400">{message}</p>}
      {busy ? <p role="status" className="text-center text-[12px]">{busy}</p> : null}
      {signed && !busy && (
        <div className="flex justify-center"><PressDepth onClick={unlock}>Unlock withdrawals</PressDepth></div>
      )}
      {!over && !accounts && !busy && <p role="status" className="text-center text-[12px]">Checking the sign-in service</p>}
      {!over && !!accounts && (
        <div className="flex flex-wrap items-center justify-center gap-2">
          {providers.map((provider) => (
            <PressDepth key={provider} disabled={!!busy || (needsPost(gate, provider) && !isPostAddress(post))} onClick={() => signIn(provider)}>
              {`Sign in with ${PROVIDER_NAMES[provider]}${signed ? " again" : ""}`}
            </PressDepth>
          ))}
        </div>
      )}
      <p className="text-center text-[12px] leading-snug">
        {accounts?.waitDays && !signed ? `An account new here can withdraw ${accounts.waitDays} day${accounts.waitDays === 1 ? "" : "s"} after its first sign-in. ` : ""}
        The operator sees which account you sign in with, and can often match it to a withdrawal by its time.
      </p>
    </div>
  );
}
