import { useEffect, useRef, useState } from "react";
import { flushSync } from "react-dom";
import * as wallet from "./client-wallet.js";
import { CAPTCHA, retryWelcome, welcome } from "./captcha.js";
import { faucetOutcome } from "./faucet.jsx";
import { faucetAdmissionPatch, faucetAskPayment, faucetPaymentIds, sameFaucetAsk } from "./faucet-asks.js";
import { faucetAttemptReturn, faucetCoordinationAvailable, faucetSubmissionBusy, forgetFaucetAttempt, readFaucetAttempt, rememberFaucetAttempt, waitForFaucetSubmission, withFaucetSubmission } from "./faucet-attempts.js";
import { createFaucetActions } from "./get-coins.js";

// Shared Activity records have per-attempt identities. Only this tab's
// session marker can establish that it returned from an unfinished ask.
export function useFaucetAsks({ offers, requests, contacts, transfers, updateRequests, updateContact, openWallet }) {
  const live = useRef(null);
  live.current = { offers, requests, contacts, transfers, updateRequests, updateContact, openWallet };
  const ask = requests.find((entry) => entry.faucet) ?? null;
  const welcomed = Object.values(contacts).find((contact) => contact.faucet)?.welcomed ?? null;
  const coordinationAvailable = faucetCoordinationAvailable(globalThis.navigator?.locks);
  const submitting = useRef(false);
  const [submittingBusy, setBusy] = useState(false);
  const [sharedBusy, setSharedBusy] = useState(() => Boolean(globalThis.navigator?.locks));
  const busy = submittingBusy || sharedBusy;
  const [notice, setNotice] = useState(null);
  const [recoveryHistory, setRecoveryHistory] = useState(null);
  const report = (error) => setNotice({ title: "Could not ask Faucet", description: error?.message || "Ask the faucet again.", error: true });
  const noteAsk = (attempt, patch) => live.current.updateRequests((list) => {
    const current = list.find((entry) => entry.faucet && entry.attempt === attempt);
    return current ? list.map((entry) => entry === current ? { ...entry, ...patch } : entry) : list;
  });

  const onAsk = async ({ provider = null, first = false } = {}) => {
    if (!wallet.FAUCET || (first && !CAPTCHA) || submitting.current) return;
    if (!provider && !first && !live.current.offers.welcome
      && live.current.requests.some((entry) => entry.faucet && entry.unavailable)) {
      report(new Error("Welcome submission is unavailable. Recheck the faucet connection or configuration before retrying."));
      return;
    }
    submitting.current = true;
    setBusy(true);
    setNotice(null);
    let entry;
    try {
      const acquired = await withFaucetSubmission(globalThis.navigator?.locks, async () => {
        await live.current.openWallet();
        const request = await wallet.faucetRequest();
        const { address } = await wallet.parseRequest(request);
        // Snapshot the opened wallet, rather than its cached/latest-twenty UI.
        const { transfers: baseline } = await wallet.getHistory(Number.MAX_SAFE_INTEGER);
        const previous = live.current.requests.find((item) => item.faucet);
        const contact = Object.values(live.current.contacts).find((item) => item.faucet);
        entry = rememberFaucetAttempt(sessionStorage, {
          request, address,
          amount: (provider ? live.current.offers.amounts.claim : live.current.offers.amounts.welcome) ?? null,
          memo: "", created: new Date().toISOString(), paid: 0, to: "Faucet", faucet: true, provider,
          recovery: !provider && Boolean(contact?.welcomed || previous?.recovery || previous?.state === "recovering"),
          state: "asked", before: faucetPaymentIds(baseline, address),
        });
        let recorded;
        flushSync(() => { recorded = live.current.updateRequests((list) => [entry, ...list.filter((item) => !item.faucet)].slice(0, 50)); });
        if (recorded === false) throw new Error("Could not save the faucet ask. Free browser storage and retry.");
        // Bind replies to this attempt, not whichever ask another tab wrote.
        const actions = createFaucetActions({
          request: async () => request,
          submit: (to) => (first ? welcome : retryWelcome)(to, { details: true }),
          faucet: wallet.FAUCET,
          navigate: (url) => location.assign(url),
          onBusy: () => {},
          onUnavailable: (reason) => {
            noteAsk(entry.attempt, { unavailable: reason });
            live.current.offers.onUnavailable?.(reason);
          },
          onStatus: (status, receipt) => {
            const patch = faucetAdmissionPatch(entry, status, receipt);
            noteAsk(entry.attempt, patch);
            const answered = { ...entry, ...patch };
            if (patch.state === "acknowledged" || (patch.recovery && !patch.payment_coins?.length)) acknowledgeUntrackedAsk(answered);
            else if (patch.recovery && faucetAskPayment(answered, baseline)) settle(answered, baseline);
          },
          onResult: (result) => {
            if (result?.error) {
              noteAsk(entry.attempt, { state: "failed", note: result.description || result.title });
              forgetFaucetAttempt(sessionStorage, entry.attempt);
            }
          },
        });
        await (provider ? actions.signIn(provider) : actions.welcome());
      });
      if (!acquired.acquired) setNotice({ title: "Faucet request in progress", description: "Another tab is submitting this wallet's request. Wait for it to finish." });
    } catch (error) {
      if (entry) forgetFaucetAttempt(sessionStorage, entry.attempt);
      report(error);
    } finally {
      if (entry && !provider) forgetFaucetAttempt(sessionStorage, entry.attempt);
      submitting.current = false;
      setBusy(false);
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
    const returned = ({ outcome = null, persisted = false } = {}) => {
      const marker = readFaucetAttempt(sessionStorage);
      const navigationType = globalThis.performance?.getEntriesByType?.("navigation")?.[0]?.type ?? "navigate";
      let handled = false;
      const applied = live.current.updateRequests((list) => {
        const current = list.find((entry) => entry.faucet);
        // Restore a missing row from this tab's public return record, but
        // never replace a different tab's newer ask with an old callback.
        const target = current ?? (outcome && marker?.provider ? marker : null);
        const patch = faucetAttemptReturn(target, marker, { outcome, navigationType, persisted });
        if (!patch) return list;
        handled = true;
        return current ? list.map((entry) => entry === current ? { ...entry, ...patch } : entry) : [{ ...target, ...patch }, ...list].slice(0, 50);
      });
      if (applied === false) handled = false;
      if (outcome && !handled) setNotice({
        title: outcome.state === "queued" ? "Faucet payment on the way" : "Faucet sign-in",
        description: outcome.note || "The payment shows in Activity when it arrives.",
        error: outcome.state === "failed",
      });
      if (marker && applied !== false && (handled || (!persisted && navigationType === "navigate"))) forgetFaucetAttempt(sessionStorage, marker.attempt);
    };
    returned({ outcome: faucetOutcome });
    const restored = (event) => { if (event.persisted) returned({ persisted: true }); };
    window.addEventListener("pageshow", restored);
    return () => window.removeEventListener("pageshow", restored);
  }, []);

  useEffect(() => {
    const amount = ask && !ask.amount && (ask.provider ? offers.amounts.claim : offers.amounts.welcome);
    if (amount) noteAsk(ask.attempt, { amount });
  }, [ask?.amount, ask?.provider, offers.amounts.welcome, offers.amounts.claim]);

  useEffect(() => {
    if (!ask?.recovery || !ask.payment_coins?.length) return;
    let active = true;
    const key = ask.attempt ?? `${ask.request}:${ask.created}`;
    (async () => {
      await live.current.openWallet();
      const history = await wallet.getHistory(Number.MAX_SAFE_INTEGER);
      if (active) setRecoveryHistory({ key, transfers: history.transfers });
    })().catch((error) => { if (active) report(error); });
    return () => { active = false; };
  }, [ask?.attempt, ask?.created, ask?.recovery, ask?.payment_coins, transfers]);

  const settle = (candidate, history) => {
    if (!faucetAskPayment(candidate, history)) return;
    // Apply against current stored state before stamping a welcome. The
    // updater is synchronous so a declined re-check has no side effects.
    let settled = null;
    const applied = live.current.updateRequests((list) => {
      const current = list.find((entry) => sameFaucetAsk(entry, candidate));
      const payment = faucetAskPayment(current, history);
      if (!payment) return list;
      settled = { entry: current, payment };
      return list.filter((entry) => entry !== current);
    });
    if (applied !== false && settled) {
      forgetFaucetAttempt(sessionStorage, settled.entry.attempt);
      if (!settled.entry.provider) {
        const contact = live.current.contacts[settled.entry.address];
        live.current.updateContact(settled.entry.address, {
          welcomed: contact?.welcomed ?? settled.payment.created ?? new Date().toISOString(),
        });
      }
    }
  };

  const acknowledgeUntrackedAsk = (candidate) => {
    let removed = false;
    const applied = live.current.updateRequests((list) => {
      const current = list.find((entry) => sameFaucetAsk(entry, candidate));
      if (!["recovering", "acknowledged"].includes(current?.state) || current.payment_coins?.length) return list;
      removed = true;
      return list.filter((entry) => entry !== current);
    });
    if (applied !== false && removed) {
      forgetFaucetAttempt(sessionStorage, candidate.attempt);
      setNotice({ title: candidate.state === "acknowledged" ? "Faucet request accepted" : "Proof redelivery requested",
        description: "The faucet accepted the request but did not identify its coins, so completion cannot be tracked. Received payments appear in Activity." });
    }
  };

  useEffect(() => {
    if (["recovering", "acknowledged"].includes(ask?.state) && !ask.payment_coins?.length) {
      acknowledgeUntrackedAsk(ask);
      return;
    }
    if (busy && !ask?.provider && ask?.state === "asked") return;
    const key = ask && (ask.attempt ?? `${ask.request}:${ask.created}`);
    // Old credited targets may have left Activity before a missing proof
    // arrives. Keep the full SDK snapshot alongside subsequent UI updates.
    const history = ask?.recovery && recoveryHistory?.key === key
      ? [...recoveryHistory.transfers, ...transfers] : transfers;
    settle(ask, history);
  }, [transfers, ask, busy, recoveryHistory]);

  return { ask, welcomed, busy, coordinationAvailable, onAsk, notice, dismissNotice: () => setNotice(null) };
}
