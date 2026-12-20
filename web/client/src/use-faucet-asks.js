import { useEffect, useLayoutEffect, useRef, useState } from "react";
import * as wallet from "./client-wallet.js";
import { CAPTCHA, WELCOME_STATUS, retryWelcome, solve, welcome } from "./captcha.js";
import { readFaucetOutcome } from "./faucet.jsx";
import { STALLED, WELCOME_CHECK_AHEAD, WELCOME_STALLED, faucetAdmissionPatch, faucetAskCheck, faucetAskPayment, faucetAskUnanswered, faucetAskWait, faucetPaymentIds, noteFaucetAskCheck, sameFaucetAsk, subscribeFaucetAskChecks } from "./faucet-asks.js";

export { STALLED, WELCOME_STALLED };
import { faucetAttemptReturn, faucetCoordinationAvailable, faucetSubmissionBusy, forgetFaucetAttempt, readFaucetAttempt, rememberFaucetAttempt, waitForFaucetSubmission, withFaucetSubmission } from "./faucet-attempts.js";
import { createFaucetActions, createTokenStore, inspectFaucetPayment, readFaucetStatus, windowOf } from "./get-coins.js";
import { FAUCET_PROVIDERS } from "./faucet-providers.js";
import { pendingFaucetLogin } from "./faucet-tab.js";

// What an ask is for: the welcome, a kept token's claim (the first of a
// sign-in pays more, `first`), or a sign-in, whose first claim follows at
// once.
const askAmount = (amounts, entry, first) => (!entry.provider ? amounts.welcome
  : entry.claim && !first ? amounts.claim
  : amounts.first ?? amounts.claim);

function needsPaymentHistory(entry) {
  if (entry.ambiguous && !entry.provider && entry.state === "queued" && !entry.payment_coins?.length) return true;
  // A recovery is read against history once it names its coins, or when
  // its answer never came back and the welcome it asks about may be held.
  if (entry.recovery || entry.state === "recovering") return Boolean(entry.payment_coins?.length) || faucetAskUnanswered(entry);
  return !entry.ambiguous && entry.state !== "acknowledged";
}

const askOwner = (bound, entry) => JSON.stringify([bound.token, entry.attempt, entry.request, entry.created]);

// Every asynchronous operation captures a wallet/network/generation binding.
// Its transactions reject after wallet replacement, including a return to
// the same public identity after another wallet has occupied the browser.
//
// A sign-in's ask is not paid by the sign-in: back from it, the ask goes on
// here (`goOn`) to fetch the claim tokens the sign-in was for and to redeem
// the first, which is what the faucet pays. A claim with a token already
// kept is its sign-in's ask again (`claim`), with no sign-in. `claims` is
// what the tokens kept in this browser leave to ask for. `view` is the
// wallet's the screen shows (wallet-view.js), which the wallet's side of an
// ask is asked of from its start.
export function useFaucetAsks({ offers, requests, welcome: savedWelcome, transfers, context, openContext, view }) {
  const live = useRef(null);
  live.current = { offers, requests, transfers, context, openContext, view };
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
  // A sign-in's outcome the faucet page returned (`onReturn`), held until
  // its ask is saved: one whose save failed is applied again before the
  // next ask.
  const pendingOutcome = useRef({ outcome: null, scope: null, attempt: null });
  const [submittingBusy, setBusy] = useState(false);
  const [sharedBusy, setSharedBusy] = useState(() => Boolean(globalThis.navigator?.locks));
  const busy = submittingBusy || sharedBusy;
  live.current.busy = busy;
  const [notice, setNotice] = useState(null);
  const [claims, setClaims] = useState(null);
  const claimsNow = useRef(null);
  claimsNow.current = claims;
  // Where the finished claim tokens are kept.
  const [store] = useState(() => (typeof localStorage === "undefined" ? null : createTokenStore({ storage: localStorage })));
  // What the kept tokens leave to ask for, read again whenever they may
  // have changed.
  const refreshClaims = useRef(() => {});
  refreshClaims.current = () => {
    const { status, providers } = live.current.offers;
    if (!store || !status) return;
    const bound = live.current.context;
    createFaucetActions({ faucet: wallet.FAUCET, tokens: tokensFor(bound), store, onBusy: () => {}, onResult: () => {}, request: async () => null })
      .view(status, providers).then((value) => { if (sameContext(bound)) setClaims(value); }).catch(() => {});
  };
  const [fullHistory, setFullHistory] = useState(null);
  live.current.fullHistory = fullHistory;
  const inspections = useRef(new Map());
  const inspectionHeads = useRef(new Map());
  const dismissedInspections = useRef(new Map());
  const dismissedHistory = useRef(new Map());
  const [inspectionRevision, setInspectionRevision] = useState(0);
  const sameContext = (bound) => live.current.context.token === bound.token;
  const current = (bound) => sameContext(bound) && bound.current();
  // The receiver handed to the faucet as a token is redeemed: `request`, for
  // the wallet that asked, and only while the keyfile stored holds its
  // address, checked under the wallet's lock. The identity alone does not
  // tell an older file of the same wallet, restored since the request was
  // saved, from the one that issued it.
  const heldRequest = async (bound, request) => {
    requireCurrent(bound);
    await wallet.requireRequestHeld(request);
    requireCurrent(bound);
    return request;
  };
  const requireCurrent = (bound) => {
    if (!sameContext(bound)) throw new Error("Wallet changed; retry with the current wallet");
    // A denied read is an error, not evidence that a different wallet won.
    bound.read();
  };
  // The wallet's side of the claim tokens, for the wallet `bound` names and
  // no other. The token requests, the tokens and the identity they are kept
  // under all come from whichever wallet is open, so each is taken only
  // while that is still `bound`'s, and checked again once it answers: an
  // ask begun for one wallet cannot go on with another's tokens after the
  // wallet is replaced.
  const tokensFor = (bound) => {
    const { view } = live.current;
    const of = (name) => async (...args) => {
      await live.current.openContext();
      requireCurrent(bound);
      const answer = await wallet.faucetTokens[name](view, ...args);
      requireCurrent(bound);
      return answer;
    };
    return { owner: of("owner"), requests: of("requests"), finish: of("finish") };
  };
  const report = (error) => setNotice({ title: "Could not ask Faucet", description: error?.message || "Ask the faucet again.", error: true });
  const noteAsk = (bound, attempt, patch) => bound.update((list) => {
    const target = list.find((entry) => entry.faucet && entry.attempt === attempt);
    const updated = target ? { ...target, ...patch } : null;
    return { rows: target ? list.map((entry) => entry === target ? updated : entry) : list, value: updated };
  });

  // What the claim tokens add to the faucet's actions for one ask, every
  // reply bound to its attempt and wallet like the others.
  const claimOptions = (bound, entry) => ({
    faucet: wallet.FAUCET, tokens: tokensFor(bound), store, onBusy: () => {},
    onTokens: () => refreshClaims.current(),
    // A token was redeemed: the faucet has the ask, as a queued welcome
    // has. Its payment showing in Activity is what settles it.
    onPaid: () => noteAsk(bound, entry.attempt, { state: "queued", note: "", step: null }),
    onResult: async (result) => {
      if (result?.error) {
        // The faucet could not pay this claim: not a sign-in's refusal.
        await noteAsk(bound, entry.attempt, { state: "failed", note: result.description || result.title, step: null, refused: false });
        if (current(bound)) forgetFaucetAttempt(sessionStorage, entry.attempt);
      } else if (result?.step) {
        await noteAsk(bound, entry.attempt, { step: result.step });
      }
    },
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
      const allocated = (target?.recovery || target?.state === "recovering") && target.payment_coins?.length
        ? history.filter((transfer) => target.payment_coins.includes(transfer.coin)) : payment ? [payment] : [];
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
    // How the ask goes on is not part of its record.
    const { resume = null, ...result } = outcome ?? {};
    if (!active() || !current(bound)) return;
    if (outcome && pending.scope && pending.scope !== bound.token) {
      pending.outcome = null;
      return;
    }
    if (outcome) pending.scope = bound.token;
    const marker = readFaucetAttempt(sessionStorage);
    // Never apply wallet A's OAuth result to wallet B, including when
    // B has no row. The marker contains only public routing metadata.
    if (marker && (marker.scope !== bound.token || (outcome && pending.attempt && marker.attempt !== pending.attempt))) {
      if (outcome) pending.outcome = null;
      return;
    }
    // A sign-in still pending in the faucet page's tab has not been left by
    // this tab's own reload: its result comes back through that page, and
    // is checked against this marker. It is pending while this wallet's
    // faucet tab record still holds that attempt's sign-in; opening Faucet
    // again or retiring the wallet drops it, and the rules below apply.
    if (!outcome && marker) {
      const login = pendingFaucetLogin(sessionStorage, bound.token);
      if (login?.attempt === marker.attempt && login.scope === marker.scope) return null;
    }
    const navigationType = globalThis.performance?.getEntriesByType?.("navigation")?.[0]?.type ?? "navigate";
    const handled = await bound.update((list) => {
      const existing = list.find((entry) => entry.faucet && entry.attempt === marker?.attempt);
      const target = existing ?? (outcome && marker?.provider
        && !list.some((entry) => entry.faucet && entry.address === marker.address) ? marker : null);
      const patch = faucetAttemptReturn(target, marker, { outcome: outcome && result, navigationType, persisted });
      if (!patch) return { rows: list, value: false };
      if (existing) return { rows: list.map((entry) => entry === existing ? { ...entry, ...patch } : entry), value: { ...existing, ...patch } };
      // A removed sign-in can return alongside unrelated retained asks.
      // Restore it without making an older callback replace a newer pane.
      const rows = [...list];
      const at = rows.findIndex((entry) => entry.faucet && entry.created < target.created);
      const restored = { ...target, ...patch,
        // Older provider markers reused the welcome address. Without their
        // old rows we cannot prove that a delayed payment belongs to them.
        ...(target.provider && !target.isolated ? { ambiguous: true } : {}),
      };
      rows.splice(at < 0 ? rows.length : at, 0, restored);
      return { rows, value: restored };
    });
    if (!active() || !current(bound)) return;
    if (outcome && pending.outcome !== outcome) return;
    // A sign-in that came back to no ask of this tab's has nothing to go on
    // with: its tokens are fetched like a restored wallet's, to be claimed
    // from the Faucet.
    if (outcome && !handled && announce) setNotice(resume ? {
      title: "Signed in", description: "Pick Faucet in Request to claim today's coins.", error: false,
    } : {
      title: outcome.state === "queued" ? "Faucet payment on the way" : "Faucet sign-in",
      description: outcome.note || "The payment shows in Activity when it arrives.", error: outcome.state === "failed",
    });
    if (resume && !handled) restoreTokens.current(bound);
    if (outcome) pending.outcome = null;
    if (marker && (handled || (!persisted && navigationType === "navigate"))) forgetFaucetAttempt(sessionStorage, marker.attempt);
    // The sign-in went through: its ask goes on.
    return resume && handled ? { entry: handled, resume } : null;
  };

  // Back from a sign-in that went through: go on with its ask, under the
  // submission lock like any other submission. `again` takes up one that a
  // reload cut short: it says nothing if another tab is at it already.
  const goOn = async (bound, entry, resume, { again = false } = {}) => {
    if (submitting.current) return;
    const operation = {};
    submitting.current = operation;
    setBusy(true);
    const failed = (note) => noteAsk(bound, entry.attempt, { state: "failed", step: null, note, refused: false }).catch(() => {});
    try {
      const acquired = await withFaucetSubmission(globalThis.navigator?.locks, async () => {
        requireCurrent(bound);
        // The receiver is handed over only while the wallet is still the
        // one that asked: it is the last step before a token is redeemed.
        const actions = createFaucetActions({ ...claimOptions(bound, entry), navigate: () => {},
          request: () => heldRequest(bound, entry.request) });
        await actions.resume(resume, { again });
      });
      if (!acquired.acquired && !again) await failed("Another tab was submitting this wallet's request. Claim today's coins from the Faucet.");
    } catch (error) {
      await failed(error?.message || "The sign-in could not be finished.");
    } finally {
      if (submitting.current === operation) { submitting.current = null; setBusy(false); }
    }
  };

  // The one automatic try per stalled welcome is spent once it holds the
  // submission lock, whether or not it then gets as far as saving its mark:
  // a failure after that must not ask again at once, while a try that never
  // got the lock has asked nothing and stays owed.
  const autoTried = useRef(new Set());
  const autoKey = (entry) => JSON.stringify([context.token, entry.attempt, entry.request, entry.created]);

  const preferredClaim = (bound, provider) =>
    provider && bound.read().find(item => item.faucet && item.provider === provider && item.isolated && !item.ambiguous);
  const onDestination = async (provider) => {
    const bound = await openContext();
    requireCurrent(bound);
    // The faucet page's own claims, which no ask of this wallet stands for,
    // are paid to a request of their own, on an address no ask uses: a
    // payment to an ask's address would be taken for that ask's. A bare
    // address is not payable.
    if (provider === "direct") {
      const request = await wallet.createRequest(live.current.view);
      requireCurrent(bound);
      return request;
    }
    // Keep the welcome address distinct even if the user previews a provider
    // before the startup lookup finishes.
    const canonical = await wallet.faucetRequest();
    requireCurrent(bound);
    const request = provider ? await wallet.faucetRequest({ provider, reuse: preferredClaim(bound, provider)?.request }) : canonical;
    requireCurrent(bound);
    const { address } = await wallet.parseRequest(request);
    requireCurrent(bound);
    return address;
  };

  // A sign-in opens in the faucet page's tab (`navigate`, from its bridge):
  // the wallet's own tab never leaves for a provider.
  const onAsk = async ({ provider = null, first = false, claim = false, auto = false, navigate = null, expectedAddress = null } = {}) => {
    // Asking again by itself needs the retry route, and says nothing when
    // there is none: the ask stays as it is.
    // Only a welcome is asked again this way. A sign-in's ask has its own
    // receiver, which the welcome route would take for a new wallet.
    const stalled = auto ? requests.find((entry) => entry.faucet && !entry.provider) : null;
    if (auto && (provider || claim || !offers.welcome || stalled?.state !== "queued" || stalled.auto)) return;
    if (!wallet.FAUCET || (first && !CAPTCHA) || submitting.current) return;
    // A claim is the ask of the sign-in its token came from, again.
    // The pane names the sign-in when several have coins to claim, and a
    // named sign-in is used as named: a button for one that has nothing
    // left (claimed in another tab, say) is refused, never answered with
    // another sign-in's token. Only a claim naming none takes the default.
    if (claim && provider && claimsNow.current && !claimsNow.current.tokens?.[provider]) {
      setNotice({ title: "Nothing to claim today",
        description: `${FAUCET_PROVIDERS[provider] ?? provider} has no coins to claim now. Check the Faucet again.`, error: true });
      return;
    }
    if (claim && !provider) provider = claimsNow.current?.provider ?? null;
    if (claim && !provider) {
      setNotice({ title: "Nothing to claim today", description: "Choose a sign-in from the Faucet.", error: true });
      return;
    }
    const firstClaim = !claim || (claimsNow.current?.tokens?.[provider] ? claimsNow.current.tokens[provider] === "first" : Boolean(claimsNow.current?.first));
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
      if (provider && !claim && !navigate) throw new Error("Open Faucet to sign in.");
      const acquired = await withFaucetSubmission(globalThis.navigator?.locks, async () => {
        if (auto) autoTried.current.add(autoKey(stalled));
        bound = await ready();
        requireCurrent(bound);
        setNotice(null);
        if (pendingOutcome.current.outcome) {
          operation.outcome = pendingOutcome.current.outcome;
          const going = await applyReturn(bound, { announce: false });
          requireCurrent(bound);
          // A sign-in that had come back and could not be saved until now
          // goes on first, under this same submission: its claim is not
          // lost to whatever is asked next.
          if (going) {
            await createFaucetActions({ ...claimOptions(bound, going.entry), navigate: () => {},
              request: () => heldRequest(bound, going.entry.request) })
              .resume(going.resume);
            requireCurrent(bound);
          }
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
        const preferred = preferredClaim(bound, provider);
        const request = provider ? await wallet.faucetRequest({ provider, reuse: preferred?.request }) : canonical;
        requireCurrent(bound);
        const { address } = provider ? await wallet.parseRequest(request) : { address: welcomeAddress };
        requireCurrent(bound);
        if (expectedAddress && address !== expectedAddress) {
          const error = new Error("The receiving address changed. Check the new address and try again.");
          error.destinationChanged = true;
          throw error;
        }
        const logical = (item) => item.faucet && (item.provider ?? null) === provider && item.address === address;
        const previous = bound.read().find(logical);
        // Rendered state can lag another tab. Under the submission lock, ask
        // again only if the stored ask is still the stalled one, unmarked.
        if (auto && (!previous || !sameFaucetAsk(previous, stalled) || previous.state !== "queued" || previous.auto)) return;
        if (provider && preferred?.request === request && !previous) throw new Error("This faucet claim changed. Retry with the current wallet.");
        const previousWelcome = bound.welcome(address);
        entry = rememberFaucetAttempt(sessionStorage, {
          scope: bound.token, request, address,
          amount: (auto ? stalled.amount : null) ?? askAmount(live.current.offers.amounts, { provider, claim }, firstClaim) ?? null,
          memo: "", created: provider && previous ? previous.created : new Date().toISOString(), paid: 0, to: "Faucet", faucet: true, provider,
          ...(provider ? { isolated: true } : {}),
          ...(claim ? { claim: true } : {}),
          // Marked so it is not asked again by itself. A manual retry of
          // that ask keeps the mark: one automatic try per stalled welcome.
          ...(auto || (!provider && previous?.auto) ? { auto: true } : {}),
          recovery: !provider && Boolean(previousWelcome || previous?.recovery || previous?.state === "recovering"),
          // The coins the faucet named for this welcome stay named: if this
          // ask's own answer never comes back, they still settle it. Its
          // answer replaces them (`faucetAdmissionPatch`), and a `new`
          // admission clears them.
          ...(!provider && previous?.payment_coins?.length ? { payment_coins: [...previous.payment_coins] } : {}),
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
          ...claimOptions(bound, entry),
          request: () => heldRequest(bound, request),
          submit: (to) => {
            requireCurrent(bound);
            // Checked again once a challenge is solved: an older file of
            // the wallet may have been restored while the worker solved it.
            return (first ? welcome : retryWelcome)(to, { details: true, recheck: () => heldRequest(bound, to) });
          },
          navigate: (url) => { requireCurrent(bound); return navigate(url, { attempt: entry.attempt, scope: bound.token }); },
          // This wallet launched the sign-in: an X one may offer to link
          // the account for tips (`signInUrl`), only on the faucet page.
          namesOptIn: !!wallet.names?.available,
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
        });
        await (claim ? actions.claim(provider) : provider ? actions.signIn(provider) : actions.welcome());
        completed = true;
      });
      if (!acquired.acquired && !auto && submitting.current === operation) setNotice((previous) => previous?.error ? previous : {
        title: "Faucet request in progress", description: "Another tab is submitting this wallet's request. Wait for it to finish.",
      });
    } catch (error) {
      if (error?.destinationChanged) throw error;
      if (!error?.noted && (!bound || sameContext(bound))) report(error);
    } finally {
      // A sign-in keeps its marker until its return through the faucet
      // page; a welcome or a claim ends here.
      if (entry && (!saved || (completed && (!provider || claim)))) forgetFaucetAttempt(sessionStorage, entry.attempt);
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
        const going = await applyReturn(bound, { persisted, active: () => active });
        if (going && active && current(bound)) return await goOn(bound, going.entry, going.resume);
        // A sign-in that had come back and was collecting its coins when
        // the page went away (a reload, say) carries on by itself: nothing
        // is left for the user to do, and nothing to explain.
        const cut = !going && !persisted && active && current(bound) && bound.read().find((entry) => entry.faucet
          && entry.provider && !entry.claim && entry.state === "asked" && entry.step === "claiming");
        if (cut) await goOn(bound, cut, cut.provider, { again: true });
      } catch (error) {
        if (outcome && (pending.outcome !== outcome || submitting.current?.outcome === outcome)) return;
        if (active && (!bound || sameContext(bound))) {
          if (outcome) setNotice({ title: "Faucet sign-in", description: `${outcome.note || "Sign-in returned."} Could not save the faucet result: ${error.message}`, error: true });
          else report(error);
        }
      }
    };
    returned();
    // The wallet's tab can still leave and come back by its own links (the
    // explorer, say). Restored from the back-forward cache, it runs none of
    // the startup above, so the same marker rules are applied here.
    const restored = (event) => { if (event.persisted) returned({ persisted: true }); };
    window.addEventListener("pageshow", restored);
    return () => { active = false; window.removeEventListener("pageshow", restored); };
  }, [context]);

  useEffect(() => {
    if (!context.current()) return;
    const amount = (entry) => askAmount(offers.amounts, entry, false);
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
  }, [context, requests, offers.amounts.welcome, offers.amounts.claim, offers.amounts.first]);

  // What the kept tokens leave to ask for; and a wallet restored here
  // fetches the tokens its sign-ins got, once for each wallet a page load
  // has open and each window of the faucet's (its first day and signing
  // key): a wallet left open across a change of keys asks for the new
  // window's. Both wait for the wallet to open, and a fetch that did not get
  // through is tried again the next time the faucet's status is read.
  const restored = useRef(null);
  const restoredAs = (bound, status) => {
    const window = windowOf(status);
    return JSON.stringify([bound.token, window?.start ?? null, window?.key ?? null]);
  };
  const restoring = useRef(false);
  // A sign-in that has just come back asked for a fetch that has not been
  // made yet: the faucet's status was not known, or another fetch was under
  // way. What the faucet said earlier today, before that sign-in, no longer
  // holds, so that fetch asks all the same (`force`).
  const forced = useRef(false);
  const restoreTokens = useRef(() => {});
  restoreTokens.current = (bound, { again = true } = {}) => {
    if (again) forced.current = true;
    const { status, providers } = live.current.offers;
    if (!status || !store || restoring.current) return;
    if (!forced.current && restored.current === restoredAs(bound, status)) return;
    const force = forced.current;
    forced.current = false;
    restoring.current = true;
    let unfinished = false;
    createFaucetActions({ faucet: wallet.FAUCET, tokens: tokensFor(bound), store, onBusy: () => {}, onResult: () => {}, request: async () => null,
      onTokens: () => refreshClaims.current() })
      .restore(status, providers, { force })
      .then((done) => {
        if (done === true && sameContext(bound)) restored.current = restoredAs(bound, status);
        else unfinished = force;
      }, () => { unfinished = force; })
      .finally(() => {
        restoring.current = false;
        // One asked for while this ran goes next. One that did not get
        // through is kept for the next time the faucet's status is read,
        // not tried again at once.
        const queued = forced.current;
        if (unfinished) forced.current = true;
        // The wallet opened, or was replaced, while this one waited: it
        // fetched nothing for the wallet now open, which gets its own turn.
        // So does a window the faucet moved to meanwhile.
        const moved = live.current.offers.status && restoredAs(bound, live.current.offers.status) !== restoredAs(bound, status);
        if (queued || moved || !sameContext(bound)) restoreTokens.current(live.current.context, { again: false });
      });
  };
  useEffect(() => { setClaims(null); }, [context]);
  useEffect(() => {
    if (!offers.status || !store) return;
    refreshClaims.current();
    restoreTokens.current(context, { again: false });
  }, [offers.status, offers.providers, context]);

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
        // A submission under way, here or in another tab, answers or
        // replaces its welcome ask itself.
        if (busy && !candidate.provider && (candidate.state === "asked" || faucetAskUnanswered(candidate))) continue;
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

  // Ask again, once, for a queued welcome whose payment has not arrived:
  // the same request, through the welcome retry, which the faucet answers
  // by queueing nothing new and delivering the proofs of what it has paid
  // this address. The ask that replaces it is marked `auto` and is not asked
  // again by itself, so a payment that never comes costs one more request,
  // not a loop. A sign-in's ask is left to its own Retry.
  const stalledWelcome = asks.find((entry) => !entry.provider) ?? null;
  const askAgain = useRef(onAsk);
  askAgain.current = onAsk;
  const stalledKey = stalledWelcome && autoKey(stalledWelcome);
  const [checkRevision, setCheckRevision] = useState(0);
  useLayoutEffect(() => subscribeFaucetAskChecks(() => setCheckRevision((count) => count + 1)), []);

  // Before that welcome's wait is up, ask the faucet once, read-only,
  // whether it still has the welcome queued: it may hold welcomes to pay
  // them together on one sigil. Queued and unpaid, the ask is held and
  // waits [`WELCOME_STALLED`] from when it was asked; anything else (not
  // queued, already paid, no answer, an older faucet that does not say)
  // leaves it the usual [`STALLED`]. A layout effect, so after a reload a
  // check is under way before the ask is first shown, not after it has
  // read as stalled. What it found is kept in memory only.
  useLayoutEffect(() => {
    const ask = stalledWelcome;
    if (ask?.state !== "queued" || ask.auto || faucetAskCheck(ask)) return;
    const created = Date.parse(ask.created);
    if (Number.isNaN(created) || Date.now() - created >= WELCOME_STALLED) return;
    let timer = null;
    const check = () => {
      timer = null;
      if (faucetAskCheck(ask)) return;
      noteFaucetAskCheck(ask, "checking");
      readFaucetStatus(ask.request, WELCOME_STATUS, solve).then(
        (status) => noteFaucetAskCheck(ask, status.queued === true && !status.payment_coins?.length ? "held" : "checked"),
        () => noteFaucetAskCheck(ask, "checked"));
    };
    const wait = created + STALLED - WELCOME_CHECK_AHEAD - Date.now();
    if (wait <= 0) check();
    else timer = setTimeout(check, wait);
    return () => { if (timer !== null) clearTimeout(timer); };
  }, [stalledKey, stalledWelcome?.state, stalledWelcome?.auto]);

  useEffect(() => {
    if (stalledWelcome?.state !== "queued" || stalledWelcome.auto || !coordinationAvailable || !offers.welcome) return;
    if (autoTried.current.has(stalledKey)) return;
    // While its check is under way, or the faucet holds it, the wait is the
    // longer one; this is set again for what the check finds.
    const ask = stalledWelcome;
    const wait = faucetAskWait(ask);
    let timer, active = true;
    const due = async () => {
      // A check begun or ended, or a hold found, since this was set: it is
      // set again for that.
      if (faucetAskWait(ask) !== wait) return;
      // Behind a submission under way, here or in another tab: look again
      // shortly rather than drop the one try. That includes a try that
      // found the lock held when this tab had not yet seen it taken.
      // `busy` is read as it stands, not depended on: a try sets it itself,
      // and restarting on that would retry at once instead of waiting.
      if (!submitting.current && !live.current.busy) await askAgain.current({ auto: true });
      if (active && !autoTried.current.has(stalledKey)) timer = setTimeout(due, 5_000);
    };
    const created = Date.parse(ask.created);
    timer = setTimeout(due, Math.max(0, (Number.isNaN(created) ? Date.now() : created) + wait - Date.now()));
    return () => { active = false; clearTimeout(timer); };
  }, [stalledKey, stalledWelcome?.state, stalledWelcome?.auto, coordinationAvailable, offers.welcome, checkRevision]);

  // A separate faucet page reports only the public OAuth outcome. The saved
  // attempt and current wallet binding remain authoritative in this tab.
  const onReturn = async ({ search, attempt, scope }) => {
    const marker = readFaucetAttempt(sessionStorage);
    const outcome = readFaucetOutcome(search);
    if (!outcome || marker?.attempt !== attempt || marker?.scope !== scope || context.token !== scope
      || (outcome.step === "claiming" && outcome.resume !== marker.provider)) {
      throw new Error("This sign-in belongs to an earlier wallet or faucet request. Open Faucet again from the wallet.");
    }
    if (submitting.current) throw new Error("The faucet request is still saving. Keep the tabs open to retry its result.");
    const bound = await openContext();
    requireCurrent(bound);
    pendingOutcome.current = { outcome, attempt, scope };
    const going = await applyReturn(bound);
    if (current(bound)) setNotice((previous) => previous?.title === "Opening sign-in…" ? null : previous);
    // The outcome is saved: the faucet page is answered now, and the claim
    // goes on here without holding its sign-in tab open. `goOn` records its
    // own failures on the ask.
    if (going) goOn(bound, going.entry, going.resume).catch(() => {});
  };

  return { ask, asks, address: activeAddress, welcomed, busy, coordinationAvailable, onAsk, onDestination, onReturn, claims, notice, dismissNotice: () => {
    if (notice?.inspection) dismissedInspections.current.set(notice.inspection, notice.description);
    if (notice?.history) dismissedHistory.current.set(notice.history, notice.description);
    setNotice(null);
  } };
}
