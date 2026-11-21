import { useEffect, useState } from "react";
import { PressDepth } from "./components/interior/press-depth";
import { inviteLink, rememberInviteSignIn } from "./invites.js";
import { MAX_TIP_RECIPIENTS } from "./tip-batch.js";

export function JoinInvite({ api, invite }) {
  const { id, outcome } = invite;
  const [code, setCode] = useState(invite.code);
  const [state, setState] = useState("loading");
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);

  function check() {
    setState("loading");
    setError("");
    api.status(id).then(() => {
      setState("open");
      if (outcome && !invite.code) setError("Sign-in did not finish. Sign in with X to continue.");
    }, (e) => {
      setState("unavailable");
      setError(e.message);
    });
  }
  useEffect(check, [api, id, outcome, invite.code]);

  async function join() {
    setBusy(true);
    setError("");
    try {
      await api.join(id, code);
      setCode(null);
      setState("joined");
    } catch (e) {
      setError(e.message);
      if (e.code === "sign_in") setCode(null);
      if (e.code === "closed" || e.code === "invite" || e.code === "full") setState("unavailable");
    } finally {
      setBusy(false);
    }
  }

  function signIn() {
    try {
      rememberInviteSignIn(sessionStorage, id);
      location.assign(api.login(id));
    } catch {
      setError("Allow session storage in this browser to sign in.");
    }
  }

  return (
    <main className="mx-auto max-w-md space-y-4 px-6 py-12">
      <h1 className="text-2xl font-bold">Sign up for tips</h1>
      {state === "loading" && <p role="status">Checking the invitation…</p>}
      {state === "open" && !code && <>
        <p>Sign in with X to join the host’s tip list. The host will see your X handle and display name if you join.</p>
        <PressDepth onClick={signIn}>Sign in with X</PressDepth>
      </>}
      {state === "open" && code && <>
        <p>You’re signed in with X. Join to share your X handle and display name with the host.</p>
        <PressDepth onClick={join} disabled={busy}>Join tip list</PressDepth>
      </>}
      {state === "joined" && <p role="status">You’re signed up. The host decides whom to tip.</p>}
      {error && <p role="alert">{error}</p>}
      {state === "unavailable" && <PressDepth onClick={check}>Check again</PressDepth>}
      <a className="block underline" href={location.pathname}>Open wallet</a>
    </main>
  );
}

export function InviteListeners({ names, onReview }) {
  const [saved, setSaved] = useState(null);
  const [review, setReview] = useState(null);
  const [excluded, setExcluded] = useState(new Set());
  const [ready, setReady] = useState(false);
  const [busy, setBusy] = useState(true);
  const [error, setError] = useState("");
  const [copied, setCopied] = useState(false);

  async function run(action) {
    setBusy(true);
    setError("");
    try {
      const invite = await names.hostInvite(action);
      setSaved(invite?.saved ?? null);
      setReview(invite?.review ?? null);
      setReady(true);
      if (!invite) {
        setExcluded(new Set());
        setCopied(false);
      }
    } catch (e) {
      setError(e.message);
    } finally {
      setBusy(false);
    }
  }
  useEffect(() => { run("review"); }, [names]);

  const link = saved && inviteLink(location.href, saved.id);
  const recipients = review?.signups.filter(({ user_id }) => !excluded.has(user_id)) ?? [];
  async function copy() {
    try {
      await navigator.clipboard.writeText(link);
      setCopied(true);
    } catch {
      setError("Select and copy the signup link.");
    }
  }

  return (
    <div className="space-y-3 text-sm">
      {ready && !saved && <PressDepth disabled={busy} onClick={() => run("create")}>Create signup link</PressDepth>}
      {review && !review.closed && <>
        <p>Share this link during your X Space. Anyone with the link can sign up with X.</p>
        <label className="block">
          <span className="font-semibold">Signup link</span>
          <input className="w-full border p-2" readOnly value={link}
            onFocus={(e) => e.target.select()} />
        </label>
        <p>{review.count} of {MAX_TIP_RECIPIENTS} signed up</p>
        <div className="flex flex-wrap gap-2">
          <PressDepth onClick={copy}>{copied ? "Link copied" : "Copy signup link"}</PressDepth>
          <PressDepth disabled={busy} onClick={() => run("review")}>Refresh count</PressDepth>
          <PressDepth disabled={busy} onClick={() => run("close")}>Close signups</PressDepth>
        </div>
      </>}
      {review?.closed && <>
        <p className="font-semibold">{review.expired ? "Invitation unavailable" : `Signups closed · ${review.count} signed up`}</p>
        {review.signups.length > 0 && <ul className="max-h-48 divide-y overflow-auto" aria-label="People signed up">
          {review.signups.map(({ user_id, handle, name }) => (
            <li key={user_id} className="flex items-center justify-between gap-3 py-2">
              <span className="min-w-0 break-words">@{handle}{name && ` · ${name}`}</span>
              <PressDepth aria-label={`${excluded.has(user_id) ? "Include" : "Remove"} @${handle}`}
                onClick={() => setExcluded((before) => {
                  const next = new Set(before);
                  if (next.has(user_id)) next.delete(user_id);
                  else next.add(user_id);
                  return next;
                })}>{excluded.has(user_id) ? "Include" : "Remove"}</PressDepth>
            </li>
          ))}
        </ul>}
        <div className="flex flex-wrap gap-2">
          {review.count > 0 && <PressDepth disabled={busy}
            onClick={() => onReview({ id: saved.id, recipients })}>
            {recipients.length ? `Review ${recipients.length} tips` : "Open saved tip list"}
          </PressDepth>}
          <PressDepth disabled={busy} onClick={() => run("clear")}>Start another invitation</PressDepth>
        </div>
      </>}
      {busy && <p role="status">Checking invitation…</p>}
      {error && <p role="alert">{error}</p>}
      {!ready && !busy && <PressDepth onClick={() => run("review")}>Try again</PressDepth>}
    </div>
  );
}
