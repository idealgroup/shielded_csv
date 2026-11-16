// Activity gives a preconfirmed payment a coin-based row ID, then a wallet
// transfer ID after receipt. Keep both names so an older payment changing
// rows cannot answer a newer ask. The coin alias also matches asks saved
// before Activity exposed the coin separately.
function paymentIds(transfer) {
  return transfer.coin ? [transfer.id, `incoming-${transfer.coin}`] : [transfer.id];
}

// How long a queued ask waits for its payment before the wallet treats it
// as stalled. A payment lands in seconds; one that has not shown by now was
// held up, or its proof never reached this wallet.
export const STALLED = 3 * 60_000;

// Whether a queued ask has waited long enough to say so: past [`STALLED`],
// or already asked again by the wallet itself (`auto`), after which nothing
// more happens unless someone retries.
export function faucetAskStalled(ask, now = Date.now()) {
  if (ask?.state !== "queued") return false;
  return Boolean(ask.auto) || now - Date.parse(ask.created) >= STALLED;
}

export function faucetPaymentIds(transfers, address) {
  return [...new Set(transfers
    .filter((transfer) => transfer.direction === "INCOMING" && transfer.counterparty === address)
    .flatMap(paymentIds))];
}

export function sameFaucetAsk(entry, candidate) {
  return Boolean(entry?.faucet && candidate && (candidate.attempt
    ? entry.attempt === candidate.attempt
    : !entry.attempt && entry.request === candidate.request && entry.created === candidate.created));
}

// Old asks can share an address without identifying which in-flight coin
// belongs to which attempt. Remember that ambiguity even after one row is
// removed or acknowledged; its payment may still arrive later.
export function preserveFaucetOwnership(rows) {
  const counts = new Map();
  for (const entry of rows) if (entry.faucet) counts.set(entry.address, (counts.get(entry.address) ?? 0) + 1);
  return rows.map((entry) => entry.faucet && counts.get(entry.address) > 1 && !entry.ambiguous
    ? { ...entry, ambiguous: true } : entry);
}

export function faucetAskPayment(ask, transfers) {
  if (!ask) return null;
  const recovering = ask.recovery || ask.state === "recovering";
  if (recovering) {
    // The faucet recovers specific coins, potentially several at this
    // address. A daily claim cannot stand in for a missing welcome proof.
    if (!ask.payment_coins?.length) return null;
    const received = new Map(transfers.filter((transfer) => transfer.direction === "INCOMING"
      && transfer.counterparty === ask.address && transfer.status === "COMPLETED")
      .map((transfer) => [transfer.coin, transfer]));
    return ask.payment_coins.every((coin) => received.has(coin)) ? received.get(ask.payment_coins[0]) : null;
  }
  if (ask.ambiguous) return null;
  const before = new Set(ask.before ?? []);
  return transfers.find((transfer) => transfer.direction === "INCOMING"
    && transfer.counterparty === ask.address
    && paymentIds(transfer).every((id) => !before.has(id))) ?? null;
}

export function faucetAdmissionPatch(ask, status, receipt = {}) {
  // A new admission is authoritative even if a previous faucet instance
  // paid this address, or the browser remembered a recovery attempt.
  if (status === "new") return { state: "queued", recovery: false, payment_coins: null, note: "" };
  if (status === "pending" && Array.isArray(receipt.payment_coins) && !receipt.payment_coins.length) {
    return { state: "queued", recovery: false, payment_coins: null, note: "" };
  }
  // An old cached subset cannot replace an absent or rejected current
  // receipt: the faucet may have paid additional coins in the meantime.
  const coins = Array.isArray(receipt.payment_coins) ? receipt.payment_coins : null;
  const recovery = status === "redelivering" || Boolean(coins?.length) || ask.recovery;
  if (!coins?.length && !Array.isArray(receipt.payment_coins)) {
    return { state: recovery ? "recovering" : "acknowledged", recovery, payment_coins: null, note: "" };
  }
  return { state: recovery ? "recovering" : "queued",
    recovery, payment_coins: recovery && coins?.length ? [...coins] : null, note: "" };
}

export function faucetAskPaid(ask, transfers) {
  return Boolean(faucetAskPayment(ask, transfers));
}
