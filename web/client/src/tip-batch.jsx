import { useEffect, useState } from "react";
import { PressDepth } from "./components/interior/press-depth";
import { SendWindowBar, useSendWindow } from "./send-window.jsx";
import { MAX_TIP_RECIPIENTS, parseTipList, tipBatchTotal } from "./tip-batch.js";
import { namesErrorMessage, noXAccount, tipProfile, tipState } from "./tips.js";

const satsLabel = (sats) => `${sats.toLocaleString()} ${sats === 1 ? "sat" : "sats"}`;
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

// A list of X handles tipped at once, each its own amount (this page
// enters one, "Sats per person", for every handle). It opens on the list
// saved in this browser (a send from Send to multiple recipients whose
// tips are still to go), until it is sent or cleared.
export function TipBatch({ names, onPaid, onActivity }) {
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
  const { handles, invalid, overLimit } = parseTipList(text);
  const total = tipBatchTotal(handles.map(() => ({ amount })));
  // Send tips opens the window (send-window.jsx): nothing is saved or sent
  // until it reaches zero, and closing the list during it sends nothing.
  const sendWindow = useSendWindow();
  const counting = sendWindow.counting;

  useEffect(() => {
    let current = true;
    names.loadTipBatch().then(({ draft, ids, delivery, resumable }) => {
      if (!current) return;
      if (draft) {
        setText(draft.recipients.map(({ handle }) => `@${handle}`).join("\n"));
        const [first] = draft.recipients;
        setAmount(draft.recipients.every((row) => row.amount === first.amount) ? String(first.amount) : "");
        setSaved(draft);
        setIds(ids);
        setDelivery(delivery);
        setPreviousInstall(resumable === false && !ids.length);
      }
      setLoaded(true);
    }, (e) => { if (current) setError(namesErrorMessage(e)); })
      .finally(() => { if (current) setBusy(""); });
    return () => { current = false; };
  }, [names]);

  async function checkRoutes() {
    setBusy("Checking tip routes…");
    setError("");
    setKeyChanged(null);
    let handle;
    try {
      const live = await Promise.all(handles.map((handle) =>
        Promise.resolve(names.profile?.(handle)).catch(() => null)));
      const missing = handles.filter((_, index) => live[index]?.state === "missing");
      if (missing.length) {
        setError(missing.map(noXAccount).join(". "));
        return;
      }
      const recipients = [];
      for (const [index, entry] of handles.entries()) {
        handle = entry;
        const found = await names.resolve(handle);
        recipients.push({
          handle,
          route: found.registered ? "registered" : "escrow",
          address: found.registered ? found.address : null,
          name: tipProfile(found, live[index]).name || "",
          amount: Number(amount),
        });
      }
      const limits = await names.batchLimits();
      setReview({ recipients, limits });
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

  function confirmSend() {
    if (busy || sendWindow.active()) return;
    setError("");
    sendWindow.start(() => send(review));
  }

  // At zero a list not saved yet is checked again against the wallet's
  // limits as they are now (`reviewed`, the review Send tips was pressed
  // on), and refused with the reason the review gives.
  async function send(reviewed) {
    setBusy("Sending tips…");
    setError("");
    let draft = saved;
    try {
      if (!draft) {
        const limits = await names.batchLimits();
        const refusal = tipBatchTotal(reviewed.recipients) > limits.balance
          ? "Your balance is too low for this list."
          : reviewed.recipients.filter(({ route }) => route === "escrow").length > limits.escrows
            ? `This wallet has room for ${limits.escrows} more claimable tips.`
            : "";
        if (refusal) {
          setReview({ ...reviewed, limits });
          return;
        }

        const id = Array.from(crypto.getRandomValues(new Uint8Array(16)), (byte) => byte.toString(16).padStart(2, "0")).join("");
        draft = { id, recipients: reviewed.recipients };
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
        if (previousInstall) {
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
  const reviewTotal = shown ? tipBatchTotal(shown.recipients) : null;
  // One amount for every recipient is shown once; mixed amounts per row.
  const each = shown?.recipients.every((row) => row.amount === shown.recipients[0].amount)
    ? shown.recipients[0].amount : null;
  const limitError = !saved && review && (reviewTotal > review.limits.balance
    ? "Your balance is too low for this list."
    : claimable > review.limits.escrows
      ? `This wallet has room for ${review.limits.escrows} more claimable tips.`
      : "");

  return (
    <div className="space-y-3 text-sm">
      {loaded && !shown && (
        <form className="space-y-3" onSubmit={(event) => {
          event.preventDefault();
          if (total && !invalid.length && !overLimit && !busy && !keyChanged) checkRoutes();
        }}>
          <label className="block space-y-1">
            <span className="font-semibold">X handles</span>
            <textarea aria-label="X handles" className={fieldClass} rows={4} value={text}
              onChange={(event) => { setText(event.target.value); setKeyChanged(null); setError(""); }}
              placeholder={"@alice\n@bob"} autoCapitalize="none" spellCheck={false} disabled={!!busy} />
          </label>
          <p>Paste up to {MAX_TIP_RECIPIENTS} handles, separated by spaces, commas, or new lines. Each handle is included once.</p>
          {!!invalid.length && <p role="alert" className="text-center max-h-24 overflow-auto break-words">Fix or remove invalid entries. {invalid.join(", ")}</p>}
          {overLimit && <p role="alert" className="text-center">There are {handles.length} unique handles. Remove {handles.length - MAX_TIP_RECIPIENTS} to continue.</p>}
          <label className="block space-y-1">
            <span className="font-semibold">Sats per person</span>
            <input aria-label="Sats per person" className={fieldClass} inputMode="numeric" value={amount}
              onChange={(event) => setAmount(event.target.value)} disabled={!!busy} />
          </label>
          {!!amount && handles.length > 0 && total === null && <p role="alert" className="text-center">Enter a positive whole amount that fits the list.</p>}
          <PressDepth type="submit" disabled={!total || !!invalid.length || overLimit || !!busy || !!keyChanged}>Review tips</PressDepth>
          {keyChanged && <PressDepth type="button" disabled={!!busy} onClick={forgetChangedKey}>Check @{keyChanged}'s new wallet</PressDepth>}
        </form>
      )}
      {shown && (
        <>
          {ids.length > 0 && <p role="status">{count === 1 ? "The wallet created the tip." : `The wallet created all ${count} tips.`}</p>}
          <p className="font-semibold">{count} {count === 1 ? "recipient" : "recipients"} · {satsLabel(reviewTotal)} total</p>
          <p>{each !== null ? `${satsLabel(each)} per person · ` : ""}{count - claimable} direct · {claimable} claimable</p>
          {claimable > 0 && <p>Recipients can claim escrowed tips by signing in with X. You can take a tip back while it remains unclaimed.</p>}
          <ul aria-label="Tip routes" className="max-h-44 divide-y divide-black/20 overflow-y-auto dark:divide-white/20">
            {shown.recipients.map(({ handle, route, address, name, amount: sats }, index) => (
              <li key={handle} className="flex justify-between gap-3 py-1.5">
                <span className="min-w-0 break-words">
                  @{handle}{name ? ` · ${name}` : ""}
                  {ids.length > 0 && <span className="block text-xs">{deliveryLabel(route, delivery[index])}</span>}
                  {!ids.length && address && <span title={address} className="block text-xs tabular-nums">
                    {address.slice(0, 8)}…{address.slice(-8)}
                  </span>}
                </span>
                <span className="shrink-0">{each === null ? `${satsLabel(sats)} · ` : ""}{route === "registered" ? "Direct" : "Claimable"}</span>
              </li>
            ))}
          </ul>
          {limitError && <p role="alert" className="text-center">{limitError}</p>}
          {previousInstall && <p role="alert" className="text-center">This list was saved before the wallet was reinstalled. Check your payment history before creating a new list.</p>}
          <div className="flex flex-wrap gap-2">
            {!ids.length && !previousInstall && (counting
              ? <SendWindowBar left={sendWindow.left} onCancel={sendWindow.cancel} />
              : <PressDepth onClick={confirmSend} disabled={!!busy || !!limitError || mustReview}>{saved ? "Resume send" : "Send tips"}</PressDepth>
            )}
            {ids.length > 0 && <PressDepth onClick={refreshDelivery} disabled={!!busy}>Refresh delivery</PressDepth>}
            {ids.length > 0 && <PressDepth onClick={onActivity} disabled={!!busy}>View Activity</PressDepth>}
            <PressDepth onClick={leaveReview} disabled={!!busy || counting}>{ids.length || previousInstall ? "Clear tip list" : "Edit and review"}</PressDepth>
          </div>
        </>
      )}
      {busy && <p role="status">{busy}</p>}
      {error && <p role="alert" className="text-center text-red-600 dark:text-red-400">{error}</p>}
    </div>
  );
}
