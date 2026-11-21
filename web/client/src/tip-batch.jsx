import { useEffect, useState } from "react";
import { randomHex } from "./invites.js";
import { PressDepth } from "./components/interior/press-depth";
import { MAX_TIP_RECIPIENTS, parseTipList, tipBatchTotal } from "./tip-batch.js";
import { namesErrorMessage, noXAccount, tipProfile, tipState } from "./tips.js";

const satsLabel = (sats) => `${sats.toLocaleString()} sats`;
const fieldClass = "w-full rounded-[10px] border-2 border-black bg-white px-3 py-2 dark:border-white dark:bg-black";

function deliveryLabel(route, row) {
  if (row?.escrow) return tipState(row.escrow);
  if (!row?.payment) return "Delivery status unavailable";
  if (route === "escrow") return "Escrow record retired";
  if (row.payment.proof_delivered) return "Proof delivered";
  if (row.payment.handoff_delivered) return "Pending handoff delivered";
  if (row.payment.status === "delivery_failed") return "Delivery will retry";
  return "Awaiting delivery";
}

export function TipBatch({ names, invite, onPaid, onActivity }) {
  const [text, setText] = useState("");
  const [amount, setAmount] = useState("");
  const [loaded, setLoaded] = useState(false);
  const [busy, setBusy] = useState("Reading saved tip list…");
  const [error, setError] = useState("");
  const [keyChanged, setKeyChanged] = useState(null);
  const [mustReview, setMustReview] = useState(false);
  const [previousInstall, setPreviousInstall] = useState(false);
  const [review, setReview] = useState(null);
  const [saved, setSaved] = useState(null);
  const [ids, setIds] = useState([]);
  const [delivery, setDelivery] = useState([]);
  const [finished, setFinished] = useState(false);
  const { handles, invalid, overLimit } = parseTipList(text);
  const entries = invite?.recipients ?? handles.map((handle) => ({ handle }));
  const total = tipBatchTotal(amount, entries.length);

  useEffect(() => {
    let current = true;
    names.loadTipBatch(invite?.id).then(({ draft, ids, delivery, resumable, invitePaid }) => {
      if (!current) return;
      if (invite && draft && draft.id !== invite.id) {
        setError("Finish or clear your other saved tip list before reviewing this invitation.");
        return;
      }
      if (invitePaid && !draft) setFinished(true);
      if (draft) {
        setText(draft.recipients.map(({ handle }) => `@${handle}`).join("\n"));
        setAmount(String(draft.amount));
        setSaved(draft);
        setIds(ids);
        setDelivery(delivery);
        setPreviousInstall(resumable === false && !ids.length);
      }
      setLoaded(true);
    }, (e) => { if (current) setError(namesErrorMessage(e)); })
      .finally(() => { if (current) setBusy(""); });
    return () => { current = false; };
  }, [names, invite]);

  async function checkRoutes() {
    setBusy("Checking tip routes…");
    setError("");
    setKeyChanged(null);
    let handle;
    try {
      const live = invite ? [] : await Promise.all(handles.map((handle) =>
        Promise.resolve(names.profile?.(handle)).catch(() => null)));
      const missing = handles.filter((_, index) => live[index]?.state === "missing");
      if (missing.length) {
        setError(missing.map(noXAccount).join(". "));
        return;
      }
      const recipients = [];
      for (const [index, entry] of entries.entries()) {
        handle = entry.handle;
        const found = await names.resolve(handle);
        const registered = found.registered && (!entry.user_id || found.user_id === entry.user_id);
        recipients.push({
          handle,
          route: registered ? "registered" : "escrow",
          address: registered ? found.address : null,
          ...(entry.user_id ? { user_id: entry.user_id } : {}),
          name: entry.user_id ? entry.name : tipProfile(found, live[index]).name || "",
        });
      }
      const limits = await names.batchLimits();
      setReview({ recipients, amount: Number(amount), limits });
    } catch (e) {
      if (e?.namesCode === "key_changed") setKeyChanged(handle);
      setError(namesErrorMessage(e, handle));
    } finally {
      setBusy("");
    }
  }

  async function forgetChangedKey() {
    setBusy(`Resetting @${keyChanged}'s saved route…`);
    try {
      await names.forget(keyChanged);
      setKeyChanged(null);
      setError("");
    } catch (e) {
      setError(namesErrorMessage(e, keyChanged));
    } finally {
      setBusy("");
    }
  }

  async function send() {
    setBusy("Sending tips…");
    setError("");
    let draft = saved;
    try {
      if (!draft) {
        const id = invite?.id ?? randomHex(16);
        draft = { id, recipients: review.recipients, amount: review.amount };
        await names.saveTipBatch(draft);
        setSaved(draft);
      }
      const paymentIds = await names.sendTipBatch(draft);
      setIds(paymentIds);
      onPaid();
      await readDelivery(draft.id).catch(() => {});
    } catch (e) {
      if (e?.namesCode === "route_changed" || e?.namesCode === "key_changed") {
        setMustReview(true);
        setError(`@${e.tipHandle}'s tip route changed. Edit and review the list to confirm the current routes.`);
      } else if (e?.paymentOutcome === "made" || e?.paymentOutcome === "unknown") {
        // Recover the saved IDs, even if the failure was after the Rust
        // call returned and did not carry paymentIds itself.
        if (await readDelivery(draft?.id).catch(() => false)) {
          onPaid();
          return;
        }
        setError("The wallet may have created these tips. Resume this list to recover their payment status.");
      } else {
        setError(namesErrorMessage(e, e?.tipHandle));
      }
    } finally {
      setBusy("");
    }
  }

  async function readDelivery(id) {
    const result = await names.loadTipBatch();
    if (result.draft?.id !== id || !result.ids.length) return false;
    setIds(result.ids);
    setDelivery(result.delivery);
    return true;
  }

  async function refreshDelivery() {
    setBusy("Checking delivery…");
    setError("");
    try {
      if (!await readDelivery(saved.id)) throw new Error("This tip list changed. Reopen it to see the saved list.");
    } catch (e) {
      setError(namesErrorMessage(e));
    } finally {
      setBusy("");
    }
  }

  async function leaveReview() {
    setBusy("Updating tip list…");
    try {
      if (saved) await names.clearTipBatch(saved.id, ids.length > 0);
      if (ids.length) onActivity();
      else {
        setSaved(null);
        setReview(null);
        setMustReview(false);
        if (previousInstall || (!invite && saved?.recipients.some((row) => row.user_id))) {
          setText("");
          setAmount("");
          setPreviousInstall(false);
        }
        setError("");
      }
    } catch (e) {
      setError(namesErrorMessage(e));
    } finally {
      setBusy("");
    }
  }

  const shown = saved ?? review;
  const count = shown?.recipients.length;
  const claimable = shown?.recipients.filter(({ route }) => route === "escrow").length;
  const reviewTotal = shown ? tipBatchTotal(shown.amount, count) : null;
  const limitError = !saved && review && (reviewTotal > review.limits.balance
    ? "Your balance is too low for this list."
    : claimable > review.limits.escrows
      ? `This wallet has room for ${review.limits.escrows} more claimable tips.`
      : "");

  return (
    <div className="space-y-3 text-sm">
      {finished && <p role="status">The wallet already created tips for this invitation.</p>}
      {loaded && !shown && !finished && (
        <form className="space-y-3" onSubmit={(event) => {
          event.preventDefault();
          if (total && !invalid.length && !overLimit && !busy && !keyChanged) checkRoutes();
        }}>
          {invite ? <p>{entries.length} selected from the closed signup list</p> : <>
          <label className="block space-y-1">
            <span className="font-semibold">X handles</span>
            <textarea aria-label="X handles" className={fieldClass} rows={4} value={text}
              onChange={(event) => { setText(event.target.value); setKeyChanged(null); setError(""); }}
              placeholder={"@alice\n@bob"} autoCapitalize="none" spellCheck={false} disabled={!!busy} />
          </label>
          <p>Paste up to {MAX_TIP_RECIPIENTS} handles, separated by spaces, commas, or new lines. Each handle is included once.</p>
          {!!invalid.length && <p role="alert" className="max-h-24 overflow-auto break-words">Fix or remove invalid entries. {invalid.join(", ")}</p>}
          {overLimit && <p role="alert">There are {handles.length} unique handles. Remove {handles.length - MAX_TIP_RECIPIENTS} to continue.</p>}
          </>}
          <label className="block space-y-1">
            <span className="font-semibold">Sats per person</span>
            <input aria-label="Sats per person" className={fieldClass} inputMode="numeric" value={amount}
              onChange={(event) => setAmount(event.target.value)} disabled={!!busy} />
          </label>
          {!!amount && entries.length > 0 && total === null && <p role="alert">Enter a positive whole amount that fits the list.</p>}
          <PressDepth type="submit" disabled={!total || !!invalid.length || overLimit || !!busy || !!keyChanged}>Review tips</PressDepth>
          {keyChanged && <PressDepth type="button" disabled={!!busy} onClick={forgetChangedKey}>Check @{keyChanged}'s new wallet</PressDepth>}
        </form>
      )}
      {shown && (
        <>
          {ids.length > 0 && <p role="status">The wallet created all {count} tips.</p>}
          <p className="font-semibold">{count} recipients · {satsLabel(reviewTotal)} total</p>
          <p>{satsLabel(shown.amount)} per person · {count - claimable} direct · {claimable} claimable</p>
          {claimable > 0 && <p>Recipients can claim escrowed tips by signing in with X. You can take a tip back while it remains unclaimed.</p>}
          <ul aria-label="Tip routes" className="max-h-44 divide-y divide-black/20 overflow-y-auto dark:divide-white/20">
            {shown.recipients.map(({ handle, route, address, name, user_id }, index) => (
              <li key={user_id ?? handle} className="flex justify-between gap-3 py-1.5">
                <span className="min-w-0 break-words">
                  @{handle}{name ? ` · ${name}` : ""}
                  {ids.length > 0 && <span className="block text-xs">{deliveryLabel(route, delivery[index])}</span>}
                  {!ids.length && address && <span title={address} className="block text-xs tabular-nums">
                    {address.slice(0, 8)}…{address.slice(-8)}
                  </span>}
                </span>
                <span className="shrink-0">{route === "registered" ? "Direct" : "Claimable"}</span>
              </li>
            ))}
          </ul>
          {limitError && <p role="alert">{limitError}</p>}
          {previousInstall && <p role="alert">This list was saved before the wallet was reinstalled. Check your payment history before creating a new list.</p>}
          <div className="flex flex-wrap gap-2">
            {!ids.length && !previousInstall && (
              <PressDepth onClick={send} disabled={!!busy || !!limitError || mustReview}>{saved ? "Resume send" : "Send tips"}</PressDepth>
            )}
            {ids.length > 0 && <PressDepth onClick={refreshDelivery} disabled={!!busy}>Refresh delivery</PressDepth>}
            {ids.length > 0 && <PressDepth onClick={onActivity} disabled={!!busy}>View Activity</PressDepth>}
            <PressDepth onClick={leaveReview} disabled={!!busy}>{ids.length || previousInstall ? "Clear tip list" : "Edit and review"}</PressDepth>
          </div>
        </>
      )}
      {busy && <p role="status">{busy}</p>}
      {error && <p role="alert" className="text-red-600 dark:text-red-400">{error}</p>}
    </div>
  );
}
