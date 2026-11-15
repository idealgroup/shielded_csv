import { useEffect, useRef, useState } from "react";
import * as wallet from "./client-wallet.js";
import { CAPTCHA, WELCOME_STATUS, retryWelcome, solve, welcome } from "./captcha.js";
import { clearFaucetOutcome, faucetOutcome } from "./faucet.jsx";
import { faucetAdmissionPatch, faucetAskPayment, faucetPaymentIds, sameFaucetAsk } from "./faucet-asks.js";
import { faucetAttemptReturn, faucetCoordinationAvailable, faucetSubmissionBusy, forgetFaucetAttempt, readFaucetAttempt, rememberFaucetAttempt, waitForFaucetSubmission, withFaucetSubmission } from "./faucet-attempts.js";
import { createFaucetActions, inspectFaucetPayment } from "./get-coins.js";

function needsPaymentHistory(entry) {
  if (entry.ambiguous && !entry.provider && entry.state === "queued" && !entry.payment_coins?.length) return true;
  if (entry.recovery || entry.state === "recovering") return Boolean(entry.payment_coins?.length);
  return !entry.ambiguous && entry.state !== "acknowledged";
}

const askOwner = (bound, entry) => JSON.stringify([bound.token, entry.attempt, entry.request, entry.created]);

// Every asynchronous operation captures a wallet/network/generation binding.
// Its transactions reject after wallet replacement, including a return to
// the same public identity after another wallet has occupied the browser.
export function useFaucetAsks({ offers, requests, welcome: savedWelcome, transfers, context, openContext }) {
  const live = useRef(null);
  live.current = { offers, requests, transfers, context, openContext };
  const asks = requests.filter((entry) => entry.faucet);
  const ask = asks[0] ?? null;
  const historyKey = JSON.stringify(asks.filter(needsPaymentHistory).map((entry) =>
    [entry.attempt, entry.request, entry.created, entry.state, entry.recovery, entry.ambiguous, entry.payment_coins]));
  const [faucetAddress, setFaucetAddress] = useState(null);
  const activeAddress = faucetAddress?.token === context.token ? faucetAddress.address : null;
  const welcomed = activeAddress && savedWelcome?.address === activeAddress
    ? savedWelcome.created : null;
  const coordinationAvailable = faucetCoordinationAvailable(globalThis.navigator?.locks);
  const submitting = useRef(null);
  const pendingOutcome = useRef(null);
  if (pendingOutcome.current === null) {
    const marker = readFaucetAttempt(sessionStorage);
    pendingOutcome.current = { outcome: faucetOutcome, scope: marker?.scope ?? null, attempt: marker?.attempt ?? null };
  }
  const [submittingBusy, setBusy] = useState(false);
  const [sharedBusy, setSharedBusy] = useState(() => Boolean(globalThis.navigator?.locks));
  const busy = submittingBusy || sharedBusy;
  const [notice, setNotice] = useState(null);
  const [fullHistory, setFullHistory] = useState(null);
  live.current.fullHistory = fullHistory;
  const inspections = useRef(new Map());
  const inspectionHeads = useRef(new Map());
  const dismissedInspections = useRef(new Map());
  const dismissedHistory = useRef(new Map());
  const [inspectionRevision, setInspectionRevision] = useState(0);
  const sameContext = (bound) => live.current.context.token === bound.token;
  const current = (bound) => sameContext(bound) && bound.current();
  const requireCurrent = (bound) => {
    if (!sameContext(bound)) throw new Error("Wallet changed; retry with the current wallet");
    // A denied read is an error, not evidence that a different wallet won.
    bound.read();
  };
  const report = (error) => setNotice({ title: "Could not ask Faucet", description: error?.message || "Ask the faucet again.", error: true });
  const noteAsk = (bound, attempt, patch) => bound.update((list) => {
    const target = list.find((entry) => entry.faucet && entry.attempt === attempt);
    const updated = target ? { ...target, ...patch } : null;
    return { rows: target ? list.map((entry) => entry === target ? updated : entry) : list, value: updated };
  });

  const settle = async (bound, candidate, history) => {
    if (candidate?.ambiguous && !candidate.provider && candidate.state === "queued" && !candidate.payment_coins?.length) {
      const before = new Set(candidate.before ?? []);
      const latestHistory = live.current.fullHistory?.token === bound.token
        ? live.current.fullHistory.transfers : history;
      const credited = latestHistory.filter((transfer) => transfer.direction === "INCOMING" && transfer.status === "COMPLETED"
        && transfer.counterparty === candidate.address
        && faucetPaymentIds([transfer], candidate.address).every((id) => !before.has(id)));
      if (!credited.length) return;
      const key = JSON.stringify([bound.token, candidate.attempt, candidate.request, [...new Set(credited.map((entry) => entry.coin ?? entry.id))].sort()]);
      const owner = JSON.stringify([bound.token, candidate.attempt, candidate.request]);
      if (!inspections.current.has(key)) inspections.current.set(key, inspectFaucetPayment(candidate.request, WELCOME_STATUS, solve));
      const job = inspections.current.get(key);
      let head = inspectionHeads.current.get(owner);
      if (head?.job !== job) { head = { job }; inspectionHeads.current.set(owner, head); }
      const latest = () => inspectionHeads.current.get(owner) === head && current(bound);
      try {
        const coins = await job;
        if (!latest()) return;
        const inspected = candidate;
        candidate = await bound.update((list) => {
          if (!latest()) return { rows: list, value: null };
          const target = list.find((entry) => sameFaucetAsk(entry, inspected));
          // Another tab or a newer lookup can already have saved exact
          // targets. An older response must never replace that evidence.
          if (!target?.ambiguous || target.provider || target.state !== "queued" || target.payment_coins?.length) {
            return { rows: list, value: null };
          }
          const updated = { ...target, state: "recovering", recovery: true, payment_coins: coins };
          return { rows: list.map((entry) => entry === target ? updated : entry), value: updated };
        });
        if (!latest()) return;
        dismissedInspections.current.delete(owner);
        setNotice((previous) => previous?.inspection === owner ? null : previous);
        if (!candidate) return;
      } catch (error) {
        const target = latest() && bound.read().find((entry) => sameFaucetAsk(entry, candidate));
        if (target?.state === "queued" && !target.payment_coins?.length
          && dismissedInspections.current.get(owner) !== error.message) setNotice((previous) => previous?.error && previous.inspection !== owner ? previous : {
          title: "Could not check faucet payment", description: error.message, error: true, inspection: owner });
        return;
      }
    }
    if (!faucetAskPayment(candidate, history)) return;
    const settled = await bound.update((list) => {
      const target = list.find((entry) => sameFaucetAsk(entry, candidate));
      const payment = faucetAskPayment(target, history);
      const allocated = target?.recovery || target?.state === "recovering"
        ? history.filter((transfer) => target.payment_coins?.includes(transfer.coin)) : payment ? [payment] : [];
      return payment ? {
        rows: list.filter((entry) => entry !== target).map((entry) => entry.faucet && entry.address === target.address
          ? { ...entry, before: [...new Set([...(entry.before ?? []), ...faucetPaymentIds(allocated, target.address)])] } : entry), value: target,
        ...(!target.provider ? { welcome: { address: target.address, created: payment.created ?? new Date().toISOString() } } : {}),
      } : { rows: list, value: null };
    });
    if (settled && current(bound)) forgetFaucetAttempt(sessionStorage, settled.attempt);
    return Boolean(settled);
  };

  // A settlement save failure belongs to its ask. It cannot replace another
  // error, such as an unsaved OAuth result, and its ask's later success or
  // removal clears it.
  const settlementFailed = (bound, candidate, error) => {
    const owner = askOwner(bound, candidate);
    if (sameContext(bound)) setNotice((previous) => previous?.error && previous.settlement !== owner ? previous : {
      title: "Could not save Faucet payment", description: error?.message || "Free browser storage and retry.",
      error: true, settlement: owner,
    });
  };

  const acknowledgeUntrackedAsk = async (bound, candidate) => {
    const owner = askOwner(bound, candidate);
    let removed;
    try {
      removed = await bound.update((list) => {
        const target = list.find((entry) => sameFaucetAsk(entry, candidate));
        const remove = ["recovering", "acknowledged"].includes(target?.state) && !target.payment_coins?.length;
        return { rows: remove ? list.filter((entry) => entry !== target) : list, value: remove ? target : null };
      });
    } catch (error) {
      if (sameContext(bound)) setNotice((previous) => previous?.error && previous.acknowledgement !== owner ? previous : {
        title: "Could not save Faucet result", description: error?.message || "Free browser storage and retry.",
        error: true, acknowledgement: owner,
      });
      return;
    }
    if (removed && current(bound)) {
      forgetFaucetAttempt(sessionStorage, removed.attempt);
      setNotice((previous) => previous?.error && previous.acknowledgement !== owner && previous.amountUpdate !== owner ? previous : {
        title: removed.state === "acknowledged" ? "Faucet request accepted" : "Proof redelivery requested",
        description: "The faucet accepted the request but did not identify its coins, so completion cannot be tracked. Received payments appear in Activity." });
    }
  };

  // Known callback results become durable before a replacement may consume
  // their marker. The return effect and manual preflight use the same rules.
  const applyReturn = async (bound, { persisted = false, active = () => true, announce = true } = {}) => {
    const pending = pendingOutcome.current;
    const outcome = pending.outcome;
    if (!active() || !current(bound)) return;
    if (outcome && pending.scope && pending.scope !== bound.token) {
      pending.outcome = null;
      clearFaucetOutcome();
      return;
    }
    if (outcome) pending.scope = bound.token;
    const marker = readFaucetAttempt(sessionStorage);
    // Never apply wallet A's OAuth result to wallet B, including when
    // B has no row. The marker contains only public routing metadata.
    if (marker && (marker.scope !== bound.token || (outcome && pending.attempt && marker.attempt !== pending.attempt))) {
      if (outcome) {
        pending.outcome = null;
        clearFaucetOutcome();
      }
      return;
    }
    const navigationType = globalThis.performance?.getEntriesByType?.("navigation")?.[0]?.type ?? "navigate";
    const handled = await bound.update((list) => {
      const existing = list.find((entry) => entry.faucet && entry.attempt === marker?.attempt);
      const target = existing ?? (outcome && marker?.provider
        && !list.some((entry) => entry.faucet && entry.address === marker.address) ? marker : null);
      const patch = faucetAttemptReturn(target, marker, { outcome, navigationType, persisted });
      if (!patch) return { rows: list, value: false };
      if (existing) return { rows: list.map((entry) => entry === existing ? { ...entry, ...patch } : entry), value: true };
      // A removed sign-in can return alongside unrelated retained asks.
      // Restore it without making an older callback replace a newer pane.
      const rows = [...list];
      const at = rows.findIndex((entry) => entry.faucet && entry.created < target.created);
      rows.splice(at < 0 ? rows.length : at, 0, { ...target, ...patch,
        // Older provider markers reused the welcome address. Without their
        // old rows we cannot prove that a delayed payment belongs to them.
        ...(target.provider && !target.isolated ? { ambiguous: true } : {}),
      });
      return { rows, value: true };
    });
    if (!active() || !current(bound)) return;
    if (outcome && pending.outcome !== outcome) return;
    if (outcome && !handled && announce) setNotice({
      title: outcome.state === "queued" ? "Faucet payment on the way" : "Faucet sign-in",
      description: outcome.note || "The payment shows in Activity when it arrives.", error: outcome.state === "failed",
    });
    if (outcome) {
      clearFaucetOutcome();
      pending.outcome = null;
    }
    if (marker && (handled || (!persisted && navigationType === "navigate"))) forgetFaucetAttempt(sessionStorage, marker.attempt);
  };

  const onAsk = async ({ provider = null, first = false } = {}) => {
    if (!wallet.FAUCET || (first && !CAPTCHA) || submitting.current) return;
    if (!provider && !first && !offers.welcome && requests.some((entry) => entry.faucet && entry.unavailable)) {
      report(new Error("Welcome submission is unavailable. Recheck the faucet connection or configuration before retrying."));
      return;
    }
    const operation = {};
    submitting.current = operation;
    setBusy(true);
    // Capture readiness now. An older click must not borrow a new wallet's
    // committed context when the initial SDK call eventually finishes.
    const ready = openContext;
    let bound, entry, saved = false, completed = false;
    try {
      const acquired = await withFaucetSubmission(globalThis.navigator?.locks, async () => {
        bound = await ready();
        requireCurrent(bound);
        setNotice(null);
        if (pendingOutcome.current.outcome) {
          operation.outcome = pendingOutcome.current.outcome;
          await applyReturn(bound, { announce: false });
          requireCurrent(bound);
        }
        const canonical = await wallet.faucetRequest();
        requireCurrent(bound);
        const { address: welcomeAddress } = await wallet.parseRequest(canonical);
        requireCurrent(bound);
        // An explicit retry also repairs a failed startup lookup, so the
        // contact book and welcome state recover without reloading.
        setFaucetAddress({ token: bound.token, address: welcomeAddress });
        const { transfers: baseline } = await wallet.getHistory(Number.MAX_SAFE_INTEGER);
        requireCurrent(bound);
        // A provider keeps its unfinished logical claim. Retire its receiver
        // after a payment, so any additional late payout cannot answer the
        // next claim; other providers and the welcome stay separate.
        if (provider) for (const previous of bound.read().filter((item) => item.faucet && item.provider === provider && item.isolated)) {
          await settle(bound, previous, baseline);
          requireCurrent(bound);
        }
        const preferred = provider && bound.read().find((item) => item.faucet && item.provider === provider && item.isolated && !item.ambiguous);
        const request = provider ? await wallet.faucetRequest({ provider, reuse: preferred?.request }) : canonical;
        requireCurrent(bound);
        const { address } = provider ? await wallet.parseRequest(request) : { address: welcomeAddress };
        requireCurrent(bound);
        const logical = (item) => item.faucet && (item.provider ?? null) === provider && item.address === address;
        const previous = bound.read().find(logical);
        if (provider && preferred?.request === request && !previous) throw new Error("This faucet claim changed. Retry with the current wallet.");
        const previousWelcome = bound.welcome(address);
        entry = rememberFaucetAttempt(sessionStorage, {
          scope: bound.token, request, address,
          amount: (provider ? live.current.offers.amounts.claim : live.current.offers.amounts.welcome) ?? null,
          memo: "", created: provider && previous ? previous.created : new Date().toISOString(), paid: 0, to: "Faucet", faucet: true, provider,
          ...(provider ? { isolated: true } : {}),
          recovery: !provider && Boolean(previousWelcome || previous?.recovery || previous?.state === "recovering"),
          state: "asked", before: provider && previous ? previous.before ?? [] : faucetPaymentIds(baseline, address),
        });
        // A retry replaces only that logical request. Other receivers retain
        // their own rows until their payment or explicit removal.
        await bound.update((list) => {
          if (provider && previous && !list.some((item) => sameFaucetAsk(item, previous))) {
            throw new Error("This faucet claim changed. Retry with the current wallet.");
          }
          return { rows: [entry, ...list.filter((item) => !logical(item))] };
        });
        saved = true;
        requireCurrent(bound);
        const actions = createFaucetActions({
          request: async () => request,
          submit: (to) => {
            requireCurrent(bound);
            return (first ? welcome : retryWelcome)(to, { details: true });
          },
          faucet: wallet.FAUCET,
          navigate: (url) => { requireCurrent(bound); location.assign(url); },
          onBusy: () => {},
          onUnavailable: async (reason) => {
            await noteAsk(bound, entry.attempt, { unavailable: reason });
            if (current(bound)) live.current.offers.onUnavailable?.(reason);
          },
          onStatus: async (status, receipt) => {
            const patch = faucetAdmissionPatch(entry, status, receipt);
            const answered = await noteAsk(bound, entry.attempt, patch);
            if (!answered || !current(bound)) return;
            if (patch.state === "acknowledged" || (patch.recovery && !patch.payment_coins?.length)) await acknowledgeUntrackedAsk(bound, answered);
            else if (patch.recovery) {
              // Stop the ask, keeping its return record, without the generic
              // report replacing this ask's own settlement error.
              try { await settle(bound, answered, baseline); }
              catch (error) { settlementFailed(bound, answered, error); error.noted = true; throw error; }
            }
          },
          onResult: async (result) => {
            if (result?.error) {
              await noteAsk(bound, entry.attempt, { state: "failed", note: result.description || result.title });
              if (current(bound)) forgetFaucetAttempt(sessionStorage, entry.attempt);
            }
          },
        });
        await (provider ? actions.signIn(provider) : actions.welcome());
        completed = true;
      });
      if (!acquired.acquired && submitting.current === operation) setNotice((previous) => previous?.error ? previous : {
        title: "Faucet request in progress", description: "Another tab is submitting this wallet's request. Wait for it to finish.",
      });
    } catch (error) {
      if (!error?.noted && (!bound || sameContext(bound))) report(error);
    } finally {
      if (entry && (!saved || (completed && !provider))) forgetFaucetAttempt(sessionStorage, entry.attempt);
      if (submitting.current === operation) { submitting.current = null; setBusy(false); }
    }
  };
  useEffect(() => {
    if (!wallet.FAUCET || !coordinationAvailable) {
      setSharedBusy(false);
      return;
    }
    let active = true;
    let waiter;
    let generation = 0;
    const check = async () => {
      const current = ++generation;
      waiter?.abort();
      waiter = null;
      try {
        const held = await faucetSubmissionBusy(globalThis.navigator?.locks);
        if (!active || current !== generation) return;
        setSharedBusy(held);
        if (held) {
          const pending = new AbortController();
          waiter = pending;
          await waitForFaucetSubmission(globalThis.navigator?.locks, { signal: pending.signal });
          if (active && current === generation && waiter === pending) check();
        }
      } catch (error) {
        if (active && current === generation && error?.name !== "AbortError") {
          // The atomic submission lock still protects a manual attempt.
          // A failed status probe must not leave its checking state stuck.
          setSharedBusy(false);
          report(error);
        }
      }
    };
    check();
    const document = globalThis.document;
    const visible = () => { if (document?.visibilityState === "visible") check(); };
    window.addEventListener("focus", check);
    window.addEventListener("online", check);
    document?.addEventListener("visibilitychange", visible);
    return () => {
      active = false; waiter?.abort(); window.removeEventListener("focus", check); window.removeEventListener("online", check);
      document?.removeEventListener("visibilitychange", visible);
    };
  }, [ask?.attempt, ask?.state, coordinationAvailable]);

  useEffect(() => {
    submitting.current = null;
    setBusy(false);
    setNotice(null);
    setFullHistory(null);
    inspections.current.clear();
    inspectionHeads.current.clear();
    dismissedInspections.current.clear();
    dismissedHistory.current.clear();
    let active = true;
    if (wallet.FAUCET) (async () => {
      const bound = await openContext();
      const request = await wallet.faucetRequest();
      if (!active || !current(bound)) return;
      const { address } = await wallet.parseRequest(request);
      if (active && current(bound)) setFaucetAddress({ token: bound.token, address });
    })().catch((error) => { if (active && sameContext(context)) report(error); });
    return () => { active = false; };
  }, [context]);

  useEffect(() => {
    const retry = () => { inspections.current.clear(); inspectionHeads.current.clear(); setInspectionRevision((value) => value + 1); };
    window.addEventListener("online", retry);
    window.addEventListener("focus", retry);
    return () => { window.removeEventListener("online", retry); window.removeEventListener("focus", retry); };
  }, []);

  useEffect(() => {
    let active = true;
    const returned = async ({ persisted = false } = {}) => {
      const pending = pendingOutcome.current;
      const outcome = pending.outcome;
      let bound;
      try {
        bound = await openContext();
        if (outcome && pending.outcome !== outcome) return;
        await applyReturn(bound, { persisted, active: () => active });
      } catch (error) {
        if (outcome && (pending.outcome !== outcome || submitting.current?.outcome === outcome)) return;
        if (active && (!bound || sameContext(bound))) {
          if (outcome) setNotice({ title: "Faucet sign-in", description: `${outcome.note || "Sign-in returned."} Could not save the faucet result: ${error.message}`, error: true });
          else report(error);
        }
      }
    };
    returned();
    const restored = (event) => { if (event.persisted) returned({ persisted: true }); };
    window.addEventListener("pageshow", restored);
    return () => { active = false; window.removeEventListener("pageshow", restored); };
  }, [context]);

  useEffect(() => {
    if (!context.current()) return;
    const amount = (entry) => entry.provider ? offers.amounts.claim : offers.amounts.welcome;
    const missing = asks.filter((entry) => !entry.amount && amount(entry));
    const owners = new Set(missing.map((entry) => askOwner(context, entry)));
    // Amount metadata and acknowledgement can fail on the same storage write.
    // Retain that warning only while its row still needs the failed update.
    setNotice((previous) => previous?.amountUpdate
      && !asks.some((entry) => !entry.amount && askOwner(context, entry) === previous.amountUpdate) ? null : previous);
    if (missing.length) context.update((list) => ({
      rows: list.map((entry) => entry.faucet && !entry.amount && amount(entry) ? { ...entry, amount: amount(entry) } : entry),
    })).then(() => {
      if (sameContext(context)) setNotice((previous) => owners.has(previous?.amountUpdate) ? null : previous);
    }).catch((error) => {
      if (sameContext(context)) setNotice((previous) => previous?.error && !owners.has(previous.amountUpdate) ? previous : {
        title: "Could not save Faucet amount", description: error?.message || "Free browser storage and retry.",
        error: true, amountUpdate: askOwner(context, missing[0]),
      });
    });
  }, [context, requests, offers.amounts.welcome, offers.amounts.claim]);

  useEffect(() => {
    if (historyKey === "[]") {
      dismissedHistory.current.delete(context.token);
      setNotice((previous) => previous?.history === context.token ? null : previous);
      return;
    }
    let active = true;
    let running = false, again = false, failed = false;
    const refresh = async () => {
      if (running) { again = true; return; }
      running = true;
      try {
        do {
          again = false;
          try {
            const bound = await openContext();
            if (!active || !current(bound)) return;
            const history = await wallet.getHistory(Number.MAX_SAFE_INTEGER);
            if (active && current(bound)) {
              failed = false;
              dismissedHistory.current.delete(bound.token);
              setFullHistory({ token: bound.token, transfers: history.transfers });
              setNotice((previous) => previous?.history === bound.token ? null : previous);
            }
          } catch (error) {
            if (active && sameContext(context)) {
              failed = true;
              const description = error?.message || "Return to this tab or reconnect to retry.";
              setNotice((previous) => previous?.error || dismissedHistory.current.get(context.token) === description ? previous : {
                title: "Could not check faucet payments", description, error: true, history: context.token,
              });
            }
          }
        } while (active && again);
      } finally { running = false; }
    };
    // A proof may be older than all twenty visible transfers. Refresh on
    // wallet receipt/reload events too, even when Activity's rows do not change.
    // Snapshot reads can themselves emit publication metadata cleanup events;
    // only incoming-payment and wallet-reload events can require another read.
    const historyEvents = new Set(["transfer_claimed", "mail_arrived", "balance_update", "wallet_changed", "wallet_reloaded"]);
    const unsubscribe = wallet.subscribeEvents?.((event) => {
      if (historyEvents.has(event.type)) refresh();
    });
    const retry = () => { if (failed) refresh(); };
    window.addEventListener("focus", retry);
    window.addEventListener("online", retry);
    refresh();
    return () => {
      active = false; unsubscribe?.();
      window.removeEventListener("focus", retry); window.removeEventListener("online", retry);
    };
  }, [context, historyKey, transfers]);

  useEffect(() => {
    if (!context.current()) return;
    // The ask settled or was removed, here or in another tab.
    setNotice((previous) => previous?.settlement
      && !asks.some((entry) => askOwner(context, entry) === previous.settlement) ? null : previous);
    const execute = async () => {
      for (const candidate of asks) {
        if (["recovering", "acknowledged"].includes(candidate.state) && !candidate.payment_coins?.length) {
          await acknowledgeUntrackedAsk(context, candidate);
          continue;
        }
        if (busy && !candidate.provider && candidate.state === "asked") continue;
        // Activity can initially contain a persisted display cache. Receipt
        // matching waits for this wallet's authoritative SDK snapshot.
        if (fullHistory?.token !== context.token) continue;
        try {
          const owner = askOwner(context, candidate);
          if (await settle(context, candidate, fullHistory.transfers)) setNotice((previous) => previous?.settlement === owner ? null : previous);
        } catch (error) { settlementFailed(context, candidate, error); }
      }
    };
    execute().catch((error) => { if (sameContext(context)) report(error); });
  }, [context, transfers, requests, busy, fullHistory, inspectionRevision]);

  return { ask, asks, address: activeAddress, welcomed, busy, coordinationAvailable, onAsk, notice, dismissNotice: () => {
    if (notice?.inspection) dismissedInspections.current.set(notice.inspection, notice.description);
    if (notice?.history) dismissedHistory.current.set(notice.history, notice.description);
    setNotice(null);
  } };
}
