import { faucetAskIsUncertain } from "./faucet-attempts.js";
import { tipRevocable } from "./tips.js";

// Which of Activity's rows a filter, a type chip and a search show. A row is
// one of `History`'s (main.jsx, `historyRows`): a transfer, a queued
// payment (`queued`), a gift this wallet made (`gift`), a request of this
// wallet's own (`asked`, a faucet ask among them), a request between it and
// a contact (`contactRequest`), one an introduction carried, open
// (`introduced`) or paid by this wallet (`introducedPaid`), or an incoming
// payment that failed (`failedIncoming`), or a claimed tip whose payout is
// on its way from the tip service (`arrivingTip`, tips.js
// `arrivingTipRows`).

// Which of Activity's segments lists a row. A paid request goes with the
// payments: "sent" for one this wallet paid (a contact's, or one an
// introduction carried), "received" for one it sent a contact that was
// paid, each beside the payment that paid it. Any other request, open or
// closed unpaid (declined, deleted, cancelled), this wallet's own (a
// payment link or QR, a faucet ask) or one a contact or an introduction
// sent it, is "requests", which no segment lists but All (one still open
// is Pending's too, `pendingGroup`). Every other row by its payment's
// direction, "received" for one that came in, "sent" for every other
// (payments, queued payments, withdrawals, gifts, tips); a failed incoming
// payment is "received".
export function activityKind(row) {
  if (row.failedIncoming || row.arrivingTip) return "received";
  if (row.contactRequest?.state === "paid") return row.contactRequest.kind === "received" ? "sent" : "received";
  if (row.introducedPaid) return "sent";
  if (row.asked || row.contactRequest || row.introduced) return "requests";
  return row.direction === "INCOMING" ? "received" : "sent";
}

// Activity's segments.
export const ACTIVITY_SEGMENTS = ["all", "sent", "received", "pending"];

// The segment a value names: Requests, which Pending replaced, reads as
// Pending, and anything else unknown as All.
export function activityFilterValue(value) {
  if (value === "requests") return "pending";
  return ACTIVITY_SEGMENTS.includes(value) ? value : "all";
}

// The label of a payment this wallet is still sending, to `destination`
// (whom or where it pays) where known.
export function sendingLabel(destination) {
  return destination ? `Sending to ${destination}` : "Sending";
}

// Where a faucet ask stands for its row (`useFaucetRow` in main.jsx) and
// for Pending, one reading for both. `faucet` is what this browser can do:
// `coordinationAvailable`, whether it can submit an ask at all; `busy`,
// whether a submission is under way in one of its tabs; `welcomeAvailable`,
// whether the faucet takes asks. `interrupted`: an ask whose submission
// never came back (its row reads Check request); `restart`, one whose
// sign-in was left unfinished (Sign-in or Claim not finished); `retryable`,
// whether the row offers Retry (Ask again for `restart`) now; `onYou`,
// whether that is the ask's next step, for one that failed, was interrupted
// or was left unfinished. A queued ask and one in recovery offer Retry too,
// should the payment not come, but wait on the faucet.
export function faucetAskState(ask, { busy = false, welcomeAvailable = false, coordinationAvailable = false } = {}) {
  const failed = ask.state === "failed";
  const uncertain = coordinationAvailable && faucetAskIsUncertain(ask, busy);
  const interrupted = ask.state === "interrupted" || (uncertain && !ask.provider);
  const restart = uncertain && Boolean(ask.provider);
  const retryable = Boolean(coordinationAvailable) && (failed || ask.state === "recovering" || ask.state === "queued" || interrupted || restart) && (!ask.unavailable || Boolean(welcomeAvailable));
  return { interrupted, restart, retryable, onYou: retryable && (failed || interrupted || restart) };
}

// A withdrawal's states once the bridge has recorded its payout, and a
// Lightning payment's once the payout service has paid it or given up
// (refunded, the coin lost on its way or held): withdraw.js and
// lightning.js. Any other is a payout still under way: a withdrawal asked
// for, or expired or rejected and asked for again; a Lightning payment
// being paid, or failed with its coins coming back.
const WITHDRAWAL_DONE = new Set(["payout_recorded"]);
const LIGHTNING_DONE = new Set(["paid", "refunded", "lost", "kept"]);

// Whether a row is still open, and on whom it waits: "you" for what this
// wallet is to act on (a contact's open request, one an introduction
// carried, a queued payment, a faucet ask whose Retry or Ask again is its
// next step and is offered now, `faucetAskState`, a withdrawal that waits
// for a post to unlock it), "others" for what it waits on (its own open
// requests and payment links and its open requests to contacts, any other
// faucet ask but one that failed, a gift link not claimed yet that can
// still be shared or taken back, a sent tip still in escrow, a withdrawal
// or Lightning payment whose payout is still under way, its own payment
// landed or not, a payment received but not in the balance yet, a claimed
// tip whose payout is on its way, a payment still being sent), null for a row that is settled. `requestStatus` is
// the wallet's word on each of its own requests (`request_status`, by
// request): only one it says is paid is settled. `faucet`: what this
// browser can do with a faucet ask (`faucetAskState`).
// Activity's Pending lists these, and its tab's badge counts the first:
// one function, so the two never disagree.
export function pendingGroup(row, { requestStatus = {}, faucet = {} } = {}) {
  if (row.queued) return "you";
  if (row.introduced) return "you";
  if (row.introducedPaid) return null;
  // A failed incoming payment waits on its sender to send it again.
  if (row.failedIncoming) return "others";
  // A claimed tip's payout waits on the tip service to land it.
  if (row.arrivingTip) return "others";
  if (row.contactRequest) {
    if (row.contactRequest.state !== "open") return null;
    return row.contactRequest.kind === "received" ? "you" : "others";
  }
  if (row.asked) {
    if (row.asked.faucet) {
      // One that failed and cannot be retried here leaves nothing to do
      // or to wait for.
      if (faucetAskState(row.asked, faucet).onYou) return "you";
      return row.asked.state === "failed" ? null : "others";
    }
    return requestStatus[row.asked.request]?.status === "paid" ? null : "others";
  }
  if (row.withdrawal) {
    if (row.withdrawal.needsToken) return "you";
    return row.status === "PENDING" || !WITHDRAWAL_DONE.has(row.withdrawal.state) ? "others" : null;
  }
  if (row.lightning) return row.status === "PENDING" || !LIGHTNING_DONE.has(row.lightning.state) ? "others" : null;
  if (row.gift) {
    // One claimed, one whose link no longer works here, one the wallet
    // never paid and one whose payment is unknown here (another wallet's,
    // or not read) leave nothing to share or take back.
    if (row.gift.status === "claimed" || row.giftHere === false || row.giftRefused) return null;
    return row.giftFunded || row.canTakeBack || row.giftGiving || row.giftTakingBack ? "others" : null;
  }
  if (tipRevocable(row.tip)) return "others";
  if (row.direction === "INCOMING" && row.status === "PRECONFIRMED") return "others";
  if (row.direction === "OUTGOING" && row.status === "PENDING") return "others";
  return null;
}

// Pending's rows: those waiting on you, then those waiting on others, each
// in Activity's order.
export function pendingRows(rows, context) {
  const you = [], others = [];
  for (const row of rows) {
    const group = pendingGroup(row, context);
    if (group === "you") you.push(row);
    else if (group === "others") others.push(row);
  }
  return { you, others };
}

// The count on Activity's tab: the rows waiting on you.
export function waitingOnYou(rows, context) {
  return pendingRows(rows, context).you.length;
}

// An Activity tab's name for a screen reader: Pending's says what waits on
// you while anything does ("Pending, 2 waiting on you"), as its dot shows.
export function activityTabLabel(option, waiting) {
  return option.value === "pending" && waiting > 0 ? `${option.label}, ${waiting} waiting on you` : option.label;
}

// The type chips under Sent, Received and Pending, in their order.
export const ACTIVITY_CHIPS = [
  { value: "all", label: "All" },
  { value: "contacts", label: "Contacts" },
  { value: "requests", label: "Requests" },
  { value: "gifts", label: "Gifts" },
  { value: "tips", label: "X tips" },
  { value: "other", label: "Other" },
];

// The type chips a row is listed under, one or more: a row of any of them
// is shown when that chip is chosen. "gifts" for a gift link this wallet
// made and for a gift claimed into it or taken back to it; "tips" for a tip
// sent to an X handle, received through one or arriving; "contacts" for a payment to
// or from a contact, a payment queued to a contact's card, and a request
// between this wallet and a contact; "requests" for a request (between this
// wallet and a contact, one an introduction carried, open or paid, and a
// payment link or QR of this wallet's) and for a payment that paid one (a
// contact's request or one an introduction carried, paid by this wallet,
// or this wallet's own request, paid to it); "other" for a row of no other
// type (payments to or from a plain address, withdrawals, Lightning
// payouts, faucet asks and faucet coins, queued payments to an address).
// A request between this wallet and a contact, and the payment that paid
// one, are under both Contacts and Requests. `contactOf(row)` is the
// contact a transfer is named for, if any (the App's `contactOfTransfer`).
export function activityRowTypes(row, contactOf = () => undefined) {
  if (row.gift || row.giftClaimed || row.giftReturned) return ["gifts"];
  if (row.tip || row.receivedTip || row.arrivingTip) return ["tips"];
  if (row.withdrawal || row.lightning) return ["other"];
  if (row.queued) return [row.queuedTo ? "contacts" : "other"];
  if (row.asked) return [row.asked.faucet ? "other" : "requests"];
  const types = [];
  const request = row.contactRequest || row.introduced || row.introducedPaid;
  if (row.contactRequest || row.paidRequest || (!request && (row.payAgainTo != null || (row.counterparty && contactOf(row))))) types.push("contacts");
  if (request || row.paidRequest || row.paidIntroduced || row.ownRequest) types.push("requests");
  return types.length ? types : ["other"];
}

// The chips offered under `segment` ("sent", "received" or "pending"; none
// under All): every chip, whether or not any row there is of its type, so
// the same types are always on offer; one that lists nothing shows the
// segment's empty state for it. The other arguments (`rows`, `contactOf`,
// `keep`, `context`) are accepted for callers that pass them and change
// nothing.
export function activityChips(rows, segment, contactOf, keep = [], context = {}) {
  if (segment !== "sent" && segment !== "received" && segment !== "pending") return [];
  return ACTIVITY_CHIPS;
}

// Whether `row` is listed under any of the chips `types` chose; none
// chosen lists every row.
export function activityTyped(row, types, contactOf) {
  return !types.length || activityRowTypes(row, contactOf).some((type) => types.includes(type));
}

// Separators an amount may be typed with.
const SEPARATORS = /[\s,.'’_]/g;

// Whether a row matches what was typed in Activity's search (`query`), from
// what the row shows (`fields`): `texts`, its label as shown, the name of
// its contact, its X handles (as `@handle`) and its memo, matched anywhere,
// case aside; `amount`, matched by its leading digits as typed, separators
// aside; `addresses`, its address or counterparty, matched from its start.
// An empty search matches every row.
export function activityMatches({ texts = [], amount = null, addresses = [] }, query) {
  const typed = String(query ?? "").trim().toLowerCase();
  if (!typed) return true;
  if (texts.some((text) => typeof text === "string" && text.toLowerCase().includes(typed))) return true;
  const digits = typed.replace(SEPARATORS, "");
  const sats = Number(amount);
  if (/^\d+$/.test(digits) && amount !== null && amount !== "" && Number.isFinite(sats) && String(Math.trunc(sats)).startsWith(digits)) return true;
  return addresses.some((address) => typeof address === "string" && address.toLowerCase().startsWith(typed));
}
