// Requests made have a rolling history. A faucet ask stays until its own
// receipt matching settles or removes it.
export const REQUEST_HISTORY_LIMIT = 50;

export function keepRequestHistory(entries) {
  let completed = 0;
  return entries.filter((entry) => entry.faucet || completed++ < REQUEST_HISTORY_LIMIT);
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

// `view` is the wallet's whose Request screen asks (wallet-view.js), which
// issues the request.
export function createRequestActions({ wallet, ready, history, view }) {
  const make = async (amount, memo) => {
    await ready;
    const request = await wallet.createRequest(view, amount, memo);
    const { address } = await wallet.parseRequest(request);
    return { request, address, amount, memo, courier: wallet.courier().current, created: new Date().toISOString(), paid: 0 };
  };
  const create = async (amount, memo, replaces) => {
    const entry = await make(amount, memo);
    // A request already paid stays in the history when it is replaced.
    await history.update((list) => {
      const original = list.find((e) => e.request === replaces && e.paid);
      // Reserve a place for the edited request even at the rolling limit;
      // otherwise editing the oldest paid request would still drop it.
      return keepRequestHistory([entry, ...(original ? [original] : []), ...list.filter((e) => e.request !== replaces)]);
    });
    return entry;
  };
  return { create };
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
  if (!fresh.length) return entry;
  const payments = { ...entry.payments, ...Object.fromEntries(fresh.map((t) => [t.id, Number(t.amount)])) };
  // An entry kept before payments were kept per transfer may know of more.
  const sum = Object.values(payments).reduce((total, amount) => total + amount, 0);
  return { ...entry, payments, paid: Math.max(entry.paid ?? 0, sum) };
}
