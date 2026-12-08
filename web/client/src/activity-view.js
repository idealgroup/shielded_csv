// Which of Activity's rows a filter, a type chip and a search show. A row is
// one of `History`'s (main.jsx, `historyRows`): a transfer, a queued
// payment (`queued`), a gift this wallet made (`gift`), a request of this
// wallet's own (`asked`, a faucet ask among them), a request between it and
// a contact (`contactRequest`) or one an introduction carried
// (`introduced`).

// Which of Activity's segments lists a row: "requests" for a request this
// wallet made (a payment link or QR, an ask to a contact, a faucet ask) or
// one a contact or an introduction sent it; otherwise its payment's
// direction, "received" for one that came in, "sent" for every other
// (payments, queued payments, withdrawals, gifts, tips).
export function activityKind(row) {
  if (row.asked || row.contactRequest || row.introduced) return "requests";
  return row.direction === "INCOMING" ? "received" : "sent";
}

// The type chips under Sent and Received, in their order.
export const ACTIVITY_CHIPS = [
  { value: "all", label: "All" },
  { value: "contacts", label: "Contacts" },
  { value: "gifts", label: "Gifts" },
  { value: "tips", label: "X tips" },
  { value: "other", label: "Other" },
];

// The one type chip a row is listed under: "gifts" for a gift link this
// wallet made and for a gift claimed into it or taken back to it; "tips"
// for a tip sent to an X handle or received through one; "contacts" for a
// payment to or from a contact, a contact's request paid or a payment
// queued to a contact's card (and a request between this wallet and a
// contact); "other" for the rest (payments to or from a plain address,
// withdrawals, Lightning payouts, faucet coins, queued payments to an
// address). `contactOf(row)` is the contact a transfer is named for, if
// any (the App's `contactOfTransfer`).
export function activityChip(row, contactOf = () => undefined) {
  if (row.gift || row.giftClaimed || row.giftReturned) return "gifts";
  if (row.tip || row.receivedTip) return "tips";
  if (row.withdrawal || row.lightning) return "other";
  if (row.queued) return row.queuedTo ? "contacts" : "other";
  if (row.contactRequest || row.paidRequest) return "contacts";
  if (row.asked || row.introduced) return "other";
  if (row.payAgainTo != null) return "contacts";
  if (row.counterparty && contactOf(row)) return "contacts";
  return "other";
}

// The chips offered under `segment` ("sent" or "received"; none under any
// other): All, and each other chip that lists at least one of `rows` there,
// before any search. A chip in `keep` is offered with none.
export function activityChips(rows, segment, contactOf, keep = []) {
  if (segment !== "sent" && segment !== "received") return [];
  const listed = new Set(rows.filter((row) => activityKind(row) === segment).map((row) => activityChip(row, contactOf)));
  return ACTIVITY_CHIPS.filter((chip) => chip.value === "all" || listed.has(chip.value) || keep.includes(chip.value));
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
