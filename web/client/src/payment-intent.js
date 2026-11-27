// A payment intent: what one review of a payment confirmed, built once, as
// its slide starts, from what the review screen showed, and frozen:
//
//   { id, to, amount, disclosure: { tell, attach }, view, requireUnpaid, listed }
//
// `to` and `amount` are the request and amount shown; `disclosure` is whom
// the payment tells who paid (`tell`, the contact the Tell switch named
// while on, or null: anonymous) and whether it carries this wallet's card
// (`attach`, explicit, never left to the sharing setting); `view` is the
// view token (wallet-view.js) of the wallet the review read its payee
// under, which the payment is made in; `requireUnpaid` asks the wallet to
// refuse a request it no longer has open (one paid from its Activity row),
// and `listed`, where that row was (`{ received: { contact, hash } }`, a
// contact's request, or `{ introduced: { card, hash } }`, one an
// introduction carried; null for none), that the wallet must find that very
// listing still holding it open: a contact's cancellation, or a dismissed
// introduction, since is not paid from a row that still shows it.
//
// The wallet carries out exactly that or nothing (`Recipient::expect`,
// `IntentPaid`): Retry, Queue, a batch and Send again pay the same intent,
// under the same `id`, so an attempt whose answer was lost is never paid a
// second time, and a payment is never made on terms nobody reviewed. A new
// intent comes only from a review whose terms differ.

import { isView, requireView, sameView } from "./wallet-view.js";

// A fresh id: 16 random bytes, as hex.
export function newIntentId() {
  const bytes = new Uint8Array(16);
  crypto.getRandomValues(bytes);
  return [...bytes].map((byte) => byte.toString(16).padStart(2, "0")).join("");
}

// A hash or mailbox as the wallet lists it: 32 bytes of hex.
const isHex32 = (value) => typeof value === "string" && /^[0-9a-fA-F]{64}$/.test(value);
const isListed = (value) => value === null || (value !== null && typeof value === "object" && (
  (Object.keys(value).join() === "received" && Number.isSafeInteger(value.received?.contact) && isHex32(value.received?.hash))
  || (Object.keys(value).join() === "introduced" && isHex32(value.introduced?.card) && isHex32(value.introduced?.hash))));
const freezeListed = (listed) => (listed ? Object.freeze(
  listed.received ? { received: Object.freeze({ contact: listed.received.contact, hash: listed.received.hash }) }
    : { introduced: Object.freeze({ card: listed.introduced.card, hash: listed.introduced.hash }) },
) : null);

const isDisclosure = (value) => value !== null && typeof value === "object"
  && (value.tell === null || Number.isSafeInteger(value.tell)) && typeof value.attach === "boolean";

// Whether `value` is an intent: one made here, or one kept (a queued row)
// and read back.
export function isIntent(value) {
  return value !== null && typeof value === "object"
    && typeof value.id === "string" && value.id !== "" && value.id.length <= 128
    && typeof value.to === "string" && value.to !== ""
    && Number.isSafeInteger(value.amount) && value.amount > 0
    && isDisclosure(value.disclosure) && isView(value.view) && isListed(value.listed ?? null);
}

// The intent for `terms` ({ to, amount, disclosure, view, requireUnpaid,
// listed }), under `id` (a queued send's), or a fresh one.
export function makeIntent({ id = newIntentId(), to, amount, disclosure, view, requireUnpaid = false, listed = null }) {
  if (!isListed(listed ?? null)) throw new TypeError("A payment's listing is a contact's request or an introduction's");
  const intent = {
    id, to: String(to ?? "").trim(), amount: Number(amount),
    disclosure: Object.freeze({ tell: disclosure?.tell ?? null, attach: disclosure?.attach === true }),
    view: requireView(view), requireUnpaid: requireUnpaid === true || !!listed, listed: freezeListed(listed),
  };
  if (!isIntent(intent)) throw new TypeError("A payment intent needs a request, an amount and its disclosure");
  return Object.freeze(intent);
}

// A kept intent read back (a queued row's), or null where it is none.
export function keptIntent(value) {
  if (!isIntent(value)) return null;
  try { return makeIntent(value); } catch { return null; }
}

// Whether `a` and `b` confirmed the same payment.
export function sameTerms(a, b) {
  return isIntent(a) && isIntent(b) && a.to === b.to && a.amount === b.amount
    && a.disclosure.tell === b.disclosure.tell && a.disclosure.attach === b.disclosure.attach
    && sameView(a.view, b.view) && a.requireUnpaid === b.requireUnpaid
    && JSON.stringify(a.listed ?? null) === JSON.stringify(b.listed ?? null);
}

// The intent a slide confirms for `terms`: `prior` itself, where the review
// shows what it confirmed (a refused payment slid again unchanged), else a
// new one, under `id` where it has one (a queued send's).
export function intentFor(terms, prior = null) {
  const next = makeIntent({ ...terms, id: terms.id ?? prior?.id });
  return sameTerms(next, prior) ? prior : terms.id ? next : makeIntent({ ...terms, id: newIntentId() });
}
