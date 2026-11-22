// Completed requests have a rolling history. Requests whose delivery might
// have happened stay separately until confirmed or explicitly removed. A
// faucet ask stays until its own receipt matching settles or removes it.
export const REQUEST_HISTORY_LIMIT = 50;
export const UNCONFIRMED_REQUEST_LIMIT = 50;
const fulfilled = (entry) => (entry.paid ?? 0) > 0 && (!entry.amount || entry.paid >= entry.amount);
const unconfirmed = (entry) => !fulfilled(entry) && (entry.delivery === "sending" || entry.delivery === "unconfirmed");
const resolvePaidDelivery = (entry) => fulfilled(entry) && (entry.delivery === "sending" || entry.delivery === "unconfirmed")
  ? { ...entry, delivery: "fulfilled", lastDeliveryError: undefined }
  : entry;

export function keepRequestHistory(entries) {
  let completed = 0;
  return entries.map(resolvePaidDelivery).filter((entry) => entry.faucet || unconfirmed(entry) || completed++ < REQUEST_HISTORY_LIMIT);
}

// Complete the durable write before asking a courier. Bound wallet storage
// serializes each read/modify/write with wallet replacement in other tabs.
export function createRequestHistory({ storage, key, changed = () => {} }) {
  const readFrom = (view) => {
    const raw = view.getItem(key);
    try {
      const saved = JSON.parse(raw ?? "[]");
      return Array.isArray(saved) ? saved : [];
    } catch {
      return [];
    }
  };
  const read = () => readFrom(storage);
  const update = (change) => {
    const apply = (view) => {
      // Changes are pure: reapply under the lock to include another tab's
      // intervening writes, rather than persisting the unlocked preview.
      const current = readFrom(view);
      const next = change(current);
      if (JSON.stringify(next) !== JSON.stringify(current)) view.setItem(key, JSON.stringify(next));
      changed(next);
      return next;
    };
    let previous;
    try { previous = read(); }
    catch (error) {
      if (!storage.transact) throw error;
      // A failed activation leaves this binding unreadable. Enter the SDK
      // lock so it can retry activation and notify the UI to bind again;
      // the transaction still rejects a stale owner or generation.
      return storage.transact(apply);
    }
    const preview = change(previous);
    if (JSON.stringify(preview) === JSON.stringify(previous)) {
      // Restore missing UI hydration without waiting behind network traffic
      // when durable history already contains the observed payments.
      changed(previous);
      return previous;
    }
    return storage.transact ? storage.transact(apply) : apply(storage);
  };
  return { read, update };
}

// The WASM courier boundary currently reports HTTP refusals as this fixed
// prefix followed by its bounded response body. Match only that outer status:
// a transport error or a peer's body may itself mention another HTTP code.
const deliveryReason = (error) => typeof error === "string" ? error : error?.message || "The courier did not confirm delivery";
function refusedDelivery(error) {
  const match = /^courier returned ([1-5]\d{2}):(?: |$)/.exec(deliveryReason(error));
  if (!match) return false;
  const status = Number(match[1]);
  // A timeout or server I/O failure may happen after storage accepted the
  // request. The courier's explicit capacity refusal (507) is before storage.
  return (status >= 400 && status < 500 && status !== 408) || status === 507;
}

export function createRequestActions({ wallet, ready, history, beforeAsk = () => {} }) {
  const delivered = (entry) => entry && (fulfilled(entry) || entry.delivery === "sent" || entry.delivery === "fulfilled");
  const make = async (amount, memo) => {
    await ready;
    const request = await wallet.createRequest(amount, memo);
    const { address } = await wallet.parseRequest(request);
    return { request, address, amount, memo, courier: wallet.courier().current, created: new Date().toISOString(), paid: 0 };
  };
  const create = async (amount, memo, replaces) => {
    const entry = await make(amount, memo);
    // A contact can still hold any request we attempted to send, even if
    // its courier never acknowledged it. Editing must leave that row intact.
    await history.update((list) => {
      const original = list.find((e) => e.request === replaces && (e.paid || e.to));
      // Reserve a place for the edited request even at the rolling limit;
      // otherwise editing the oldest contact request would still drop it.
      return keepRequestHistory([entry, ...(original ? [original] : []), ...list.filter((e) => e.request !== replaces)]);
    });
    return entry;
  };
  const ask = async (contact, amount, memo) => {
    const target = contact.request;
    // Reject local input errors before recording an attempted delivery.
    const parsed = await wallet.parseRequest(target);
    if (!parsed.courier) throw new Error("This contact has no courier");
    // Reconcile observed payments before deciding whether an old attempt
    // is still unpaid. Wait for its durable save or stop the ask.
    await beforeAsk();
    let entry = history.read().find((e) => unconfirmed(e) && e.askedFrom === target && (e.amount || 0) === (amount || 0) && e.memo === memo);
    const uncertainBeforeAttempt = !!entry;
    if (!entry) {
      if (history.read().filter(unconfirmed).length >= UNCONFIRMED_REQUEST_LIMIT) {
        throw new Error("Remove an unconfirmed request before asking another contact");
      }
      entry = { ...await make(amount, memo), to: contact.name, askedFrom: target, delivery: "sending" };
    }
    // Recheck capacity after asynchronous issuance. No unresolved attempt is
    // evicted to make room, and a storage error stops before any network send.
    const sending = await history.update((list) => {
      if (!list.some((e) => e.request === entry.request) && list.filter(unconfirmed).length >= UNCONFIRMED_REQUEST_LIMIT) {
        throw new Error("Remove an unconfirmed request before asking another contact");
      }
      const kept = list.find((e) => e.request === entry.request);
      if (delivered(kept)) return list;
      // A result belongs to this attempt. Another tab can retry the same
      // request before this tab gets its turn to save the courier's answer.
      const deliveryAttempt = (kept?.deliveryAttempt ?? entry.deliveryAttempt ?? 0) + 1;
      return [{ ...(kept ?? entry), delivery: "sending", deliveryAttempt, lastDeliveryError: undefined }, ...list.filter((e) => e.request !== entry.request)];
    });
    const attempted = sending.find((e) => e.request === entry.request);
    if (delivered(attempted)) return;
    const attempt = attempted.deliveryAttempt;
    try {
      await wallet.sendRequest(target, entry.request);
    } catch (error) {
      const reason = deliveryReason(error);
      const missingAddress = error?.code === "RequestAddressMissing";
      const refused = missingAddress || refusedDelivery(error);
      let saved;
      try {
        saved = await history.update((list) => {
          const current = list.find((e) => e.request === entry.request);
          // Never erase a later retry or downgrade a confirmed delivery.
          // The counter is optional for history saved before attempt tracking.
          if (!current || delivered(current) || current.deliveryAttempt !== attempt) return list;
          // A first, explicitly refused attempt was never handed out. A
          // refused retry cannot rule out delivery of an earlier attempt.
          if (refused && !uncertainBeforeAttempt) {
            return list.filter((e) => e.request !== entry.request);
          }
          return keepRequestHistory(list.map((e) => e.request === entry.request
            ? resolvePaidDelivery({ ...e, delivery: "unconfirmed", lastDeliveryError: reason })
            : e));
        });
      } catch {
        throw new Error(`${reason}. Could not save the delivery result; the attempted request is still kept in Activity.`);
      }
      const current = saved.find((e) => e.request === entry.request);
      if (delivered(current)) return;
      if (refused && !current) throw new Error(reason);
      if (missingAddress) throw new Error(`${reason}. The earlier attempt is kept in Activity.`);
      throw new Error(`${reason}. Delivery unconfirmed. The request is kept in Activity; retrying sends the same request.`);
    }
    await history.update((list) => keepRequestHistory(list.map((e) => e.request === entry.request ? { ...e, delivery: fulfilled(e) ? "fulfilled" : "sent", lastDeliveryError: undefined } : e)));
  };
  return { create, ask };
}

// `entry` with the payments among `transfers` it has not kept yet: it has an
// address of its own, so the payments received on that address answer it.
export function withPayments(entry, transfers) {
  // Faucet attempts reuse one address. Their baseline and recovery targets,
  // rather than an address's accumulated payments, decide completion.
  if (entry.faucet) return entry;
  const fresh = transfers.filter(
    (t) => t.direction === "INCOMING" && t.status !== "PRECONFIRMED" && t.counterparty === entry.address && !(t.id in (entry.payments ?? {})),
  );
  if (!fresh.length) return resolvePaidDelivery(entry);
  const payments = { ...entry.payments, ...Object.fromEntries(fresh.map((t) => [t.id, Number(t.amount)])) };
  // An entry kept before payments were kept per transfer may know of more.
  const sum = Object.values(payments).reduce((total, amount) => total + amount, 0);
  return resolvePaidDelivery({ ...entry, payments, paid: Math.max(entry.paid ?? 0, sum) });
}
