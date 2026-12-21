import { faucetAskIsUncertain } from "./faucet-attempts.js";
import { tipLabel, tipRevocable } from "./tips.js";

// Which of Activity's rows a filter, a type chip and a search show. A row is
// one of `History`'s (main.jsx, `historyRows`): a transfer, a queued
// payment (`queued`), a gift this wallet made (`gift`), a request of this
// wallet's own (`asked`, a faucet ask among them), a request between it and
// a contact (`contactRequest`), one an introduction carried, open
// (`introduced`) or paid by this wallet (`introducedPaid`), or an incoming
// payment that failed (`failedIncoming`), or a claimed tip whose payout is
// on its way from the tip service (`arrivingTip`, tips.js
// `arrivingTipRows`), or a payment or tip this tab is still handing to the
// wallet (`sending`, `sendingRows`).

// The line under a row of a send still with the wallet (`sendingRows`).
export const SENDING_MEMO = "Sending…";

// The rows of a send this tab handed to the wallet a moment ago and the
// wallet has not finished (status "SENDING"): one a payment (`payments`,
// each `{ amount, to, address, contact, queued }`: `to` whom Send names it
// for, a contact's or a label's name or the shortened address; `contact`,
// whether that is a contact; `queued`, the queued payment it pays, if any)
// and one a tip (`tips`, each `{ handle, amount }`), as the wallet's own
// rows will be once it has made them. A tip carries its handle (`tip`), so
// it reads, and is pictured and typed, as the tip's own row will be. They
// carry no transfer: no id, coin, nullifier or payee the wallet gave, so
// nothing that acts on a payment the wallet made (its proof, the explorer,
// Pay again, Name, Take back) offers anything on them. `send`: the send's
// id, `view`, the wallet it is made in; `before`, the ids of the transfers
// the history listed when it began (`sendingMatches`); `created`, now. The
// rows are the tab's alone and are not kept (main.jsx, `sending`).
export function sendingRows({ send, view = null, before = [], payments = [], tips = [], created = new Date().toISOString() }) {
  const listed = new Set([...before].map(String));
  const row = (i, amount, sending, extra = {}) => ({
    id: `sending:${send}:${i}`, direction: "OUTGOING", status: "SENDING", amount, created, memo: SENDING_MEMO,
    sending: { send, view, before: listed, ...sending }, ...extra,
  });
  return [
    ...payments.map((p, i) => row(i, p.amount, { kind: "payment", to: p.to ?? null, address: p.address ?? null, contact: Boolean(p.contact), queued: p.queued ?? null })),
    ...tips.map((t, i) => row(payments.length + i, t.amount, { kind: "tip", to: null, address: null, contact: false, queued: null }, { tip: { handle: t.handle } })),
  ];
}

// How sending rows leave (main.jsx, `send`). Each of a send's kinds
// ("payment", "tip") is marked settled once the wallet has made it
// (`settleSending`, `at` a number counted up at each mark). A history read
// that began after that mark lists what was made, and once it is shown
// (`dropSettled`, `reading` the count when it began, `history` its
// transfers, `inView(row)` whether a row is of the wallet it read) a
// settled row whose payment it lists (`sendingMatches`) is
// kept as done (`done`, with `transfer`, the id of the payment it gave way
// to): that payment's row is then drawn under the sending row's key
// (`sendingView`), so Activity updates the one row in place rather than
// fading one out and another in. A done row goes once a shown history no
// longer lists its payment, so the list never grows without bound; a
// settled row whose payment that history does not list (one Send knew no
// address for, say) goes at once. Once the send is over, whatever of it
// was not made goes at once (`dropUnsettled`). Each returns `list` itself
// where nothing changes.
export function settleSending(list, send, kind, at) {
  let changed = false;
  const next = list.map((row) => {
    if (row.sending.send !== send || row.sending.kind !== kind || row.sending.settledAt != null) return row;
    changed = true;
    return { ...row, sending: { ...row.sending, settledAt: at } };
  });
  return changed ? next : list;
}
export function dropSettled(list, reading, history = [], inView = () => true) {
  const matched = sendingMatches(list.filter(inView), history);
  const listed = new Set(history.map((t) => String(t.id)));
  let changed = false;
  const next = [];
  for (const row of list) {
    const { done, transfer, settledAt } = row.sending;
    if (!inView(row)) {
      // Another wallet's: what it made, done or not, is for no history of
      // this one to list, and is not shown here.
      if (done || settledAt != null) changed = true;
      else next.push(row);
    } else if (done) {
      if (listed.has(String(transfer))) next.push(row);
      else changed = true;
    } else if (settledAt != null && settledAt <= reading) {
      changed = true;
      if (matched.has(row.id)) next.push({ ...row, sending: { ...row.sending, done: true, transfer: matched.get(row.id) } });
    } else next.push(row);
  }
  return changed ? next : list;
}
export function dropUnsettled(list, send) {
  const next = list.filter((row) => row.sending.send !== send || row.sending.settledAt != null);
  return next.length === list.length ? list : next;
}

// The payment of `transfers` each sending row of `rows` not yet done
// stands for, by row id (a transfer's id): a sent transfer not listed when
// its send began (`before`) of the same amount, for a tip to the same
// handle, for a payment to the same address. The transfers done rows gave
// way to are theirs, and each transfer stands for one row at most. Rows
// are matched in their order, so the same rows and transfers always match
// alike: a row matched by an early read (one asked for while the wallet
// was still making it, and run after) is matched to the same transfer
// when it is settled (`dropSettled`), and its key never changes between
// the two renders.
export function sendingMatches(rows, transfers) {
  const matched = new Map();
  if (!rows.length) return matched;
  const used = new Set(rows.filter((row) => row.sending.done).map((row) => String(row.sending.transfer)));
  const handleOf = (t) => String(t.tipHandle ?? t.tip?.handle ?? "").toLowerCase();
  for (const row of rows) {
    if (row.sending.done) continue;
    const { before, kind, address } = row.sending;
    const match = transfers.find((t) => t.direction === "OUTGOING" && !used.has(String(t.id)) && !before?.has(String(t.id))
      && Number(t.amount) === Number(row.amount)
      && (kind === "tip" ? handleOf(t) === String(row.tip?.handle ?? "").toLowerCase() : address != null && t.counterparty === address));
    if (!match) continue;
    used.add(String(match.id));
    matched.set(row.id, match.id);
  }
  return matched;
}

// What a wallet's sending rows (`rows`, done ones among them) show beside
// `transfers`, the wallet's history as shown: `shown`, the rows still
// shown, neither done nor standing for a payment the history lists
// (`sendingMatches`); `keys`, by transfer id, the key of the sending row
// each listed payment took the place of (a done row's own payment, or one
// matched now), for that payment's row to be drawn under, so the row is
// the same one throughout; `pending`, the rows not done, which alone count
// as being sent (a queued payment's row is hidden for one, say).
export function sendingView(rows, transfers) {
  if (!rows.length) return { shown: rows, keys: new Map(), pending: rows };
  const matched = sendingMatches(rows, transfers);
  const listed = new Set(transfers.map((t) => String(t.id)));
  const keys = new Map();
  for (const row of rows) {
    if (row.sending.done) {
      if (listed.has(String(row.sending.transfer))) keys.set(String(row.sending.transfer), row.id);
    } else if (matched.has(row.id)) keys.set(String(matched.get(row.id)), row.id);
  }
  const pending = rows.filter((row) => !row.sending.done);
  return { shown: pending.filter((row) => !matched.has(row.id)), keys, pending };
}

// A sending row's label: a tip's as its own row will read it (`tipLabel`),
// a payment's as a payment still being sent reads (`sendingLabel`).
export function sendingRowLabel(row) {
  return row.tip ? tipLabel(row.tip) : sendingLabel(row.sending?.to);
}

// Which of Activity's segments lists a row. A paid request goes with the
// payments: "sent" for one this wallet paid (a contact's, or one an
// introduction carried), "received" for one it sent a contact that was
// paid, each beside the payment that paid it. Any other request, open or
// closed unpaid (declined, deleted, cancelled), this wallet's own (a
// payment link or QR, a faucet ask) or one a contact or an introduction
// sent it, is "requests", which no segment lists but All (one still open
// is Pending's too, `pendingGroup`). Every other row by its payment's
// direction, "received" for one that came in, "sent" for every other
// (payments, queued payments, payments and tips still being sent,
// withdrawals, gifts, tips); a failed incoming payment is "received".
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
// tip whose payout is on its way, a payment still being sent, the wallet
// still making a payment or tip this tab handed it), null for a row that
// is settled. `requestStatus` is
// the wallet's word on each of its own requests (`request_status`, by
// request): only one it says is paid is settled. `faucet`: what this
// browser can do with a faucet ask (`faucetAskState`).
// Activity's Pending lists these, and its tab's badge counts the first:
// one function, so the two never disagree.
export function pendingGroup(row, { requestStatus = {}, faucet = {} } = {}) {
  // A send the wallet is still making waits on the wallet, never on you.
  if (row.sending) return "others";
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
// A payment or tip still being sent is typed as its own row will be: a tip
// under X tips, a payment to a contact under Contacts, any other payment
// under Other. A request between this wallet and a contact, and the payment that paid
// one, are under both Contacts and Requests. `contactOf(row)` is the
// contact a transfer is named for, if any (the App's `contactOfTransfer`).
export function activityRowTypes(row, contactOf = () => undefined) {
  if (row.sending) return [row.tip ? "tips" : row.sending.contact ? "contacts" : "other"];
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
