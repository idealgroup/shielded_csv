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
  // `wallet`, when given, is the wallet view (wallet-view.js) the change
  // is for: it runs only in that wallet's turn, as `change(list, turn)`,
  // with `turn` what it may read of that wallet there (`requestStatus`).
  // The unlocked preview has no turn.
  const update = (change, wallet = null) => {
    const apply = (view, turn) => {
      // Changes are pure: reapply under the lock to include another tab's
      // intervening writes, rather than persisting the unlocked preview.
      const current = readFrom(view);
      const next = change(current, turn);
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
      return storage.transact(apply, wallet);
    }
    const preview = change(previous);
    if (JSON.stringify(preview) === JSON.stringify(previous)) {
      // Restore missing UI hydration without waiting behind network traffic
      // when durable history already contains the observed payments.
      changed(previous);
      return previous;
    }
    return storage.transact ? storage.transact(apply, wallet) : apply(storage);
  };
  return { read, update };
}

// Whether the wallet, in the turn that decides it (`turn`, from a history
// update bound to its view), says `request` has been answered: paid in part
// or in full, or a payment to it on its way. One it cannot say of (no turn,
// as in the unlocked preview, or a status it cannot read) counts as
// answered: an entry is never dropped for want of an answer.
export function answeredIn(turn, request) {
  const status = turn?.requestStatus?.(request);
  if (!status) return true;
  // `pending` is a decimal string (it may pass what a number holds).
  try {
    return status.status !== "open" || BigInt(status.pending ?? 0) > 0n;
  } catch {
    return true;
  }
}

// `view` is the wallet's whose Request screen asks (wallet-view.js), which
// issues the request and whose history is written.
export function createRequestActions({ wallet, ready, history, view }) {
  const make = async (amount, memo) => {
    await ready;
    const request = await wallet.createRequest(view, amount, memo);
    const { address } = await wallet.parseRequest(request);
    return { request, address, amount, memo, courier: wallet.courier().current, created: new Date().toISOString() };
  };
  const create = async (amount, memo, replaces) => {
    const entry = await make(amount, memo);
    // A request already answered stays in the history when it is replaced,
    // as the wallet says in the turn that writes the history.
    await history.update((list, turn) => {
      const original = list.find((e) => e.request === replaces && answeredIn(turn, e.request));
      // Reserve a place for the edited request even at the rolling limit;
      // otherwise editing the oldest paid request would still drop it.
      return keepRequestHistory([entry, ...(original ? [original] : []), ...list.filter((e) => e.request !== replaces)]);
    }, view);
    return entry;
  };
  return { create };
}
