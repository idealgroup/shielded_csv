// Requests between this wallet and its contacts, as Activity rows. The wallet
// keeps each one's outcome (`sent_requests()`, `received_requests()`); this
// maps them, with the payments received, to what Activity shows.

const isoTime = (seconds) => {
  const date = new Date(Number(seconds) * 1000);
  return seconds && !Number.isNaN(date.getTime()) ? date.toISOString() : null;
};

// A request that ended unpaid greys out; only these may be hidden.
const SETTLED = new Set(["declined", "cancelled", "dismissed"]);

// What a row says of its request's state: the short `label` beside the amount,
// what the meta line says of a request that ended unpaid (never the state itself, which the label already says), and
// whether the row is greyed out.
function outcome(row) {
    if (row.kind === "sent") {
    if (row.state === "declined") return { label: "Deleted", phrase: "Never paid", muted: true };
    if (row.state === "cancelled") return { label: "Cancelled", phrase: "Never paid", muted: true };
  } else {
    if (row.state === "dismissed") return { label: "Declined", phrase: "Never paid", muted: true };
    if (row.state === "cancelled") return { label: "Deleted", phrase: "Never paid", muted: true };
  }
  return { label: row.state === "paid" ? "Paid" : "Open", phrase: "", muted: false };
}

// `{ rows, paid }`: `rows` the requests to show, newest first, each `{ id,
// kind: "sent" | "received", state, name, amount, memo, hash, created,
// request (a received one that can be paid), address (where its payment
// goes, as the wallet gives it: a sent one's, and a received one's from its
// listing), mailbox (a received one's, where its payment goes), marker,
// label, phrase, muted, payment }`. A
// received request is keyed by the wallet's `id` for it, the request hash and
// the contact that sent it: one request two contacts sent is a row each, each
// with its own name and its own listing. A paid request keeps its row,
// marked Paid, beside the payment that paid it: `payment` names that
// payment's id among `transfers` where it is plainly the request's (below),
// else null. `paid` maps the id of such a payment to `{ name, memo, kind }`,
// which labels that payment's own row with the request (an incoming payment
// for one sent, an outgoing payment for one received). A received request's
// records label a payment only when it is plainly theirs: the one payment to
// their mailbox among `transfers`, and the only one there in the wallet's
// whole history (`mailboxPayments`, counted before Activity's limit, so a
// later payment is not taken for one that has left the list), and the only
// request paid there (the records of one request two contacts sent are one
// request); otherwise nothing says which payment paid which, and each record
// keeps its own row.
// An outgoing payment names the contact whose requests it paid only where
// the wallet recorded that the payment went to that contact (its `payee`):
// one of a request two contacts sent, or of one the wallet marked
// `contested` when it paid (another contact had sent a request to that
// mailbox), names neither of them, and `name` is null; a request another
// contact sends to the mailbox later changes nothing.
// `requested` is the listed incoming requests that can be paid (`request`
// among them); `hidden` the markers of the rows removed from view, a row's
// `marker` being what removing it hides: a sent request's hash, and a
// received one's `id`, so removing one contact's row leaves another's of the
// same request. A received request's hash, as markers named it before rows
// were per contact, still hides each of its rows.
export function contactRequestRows({ sent = [], received = [], requested = [], transfers = [], mailboxPayments, hidden = [] }) {
  const rows = [];
  const paid = {};
  const hide = new Set(hidden);
  const hiddenReceived = (id, hash) => hide.has(id) || hide.has(hash);
  const answering = (direction, key) => new Map(
    transfers.filter((t) => t.direction === direction && t.status !== "PRECONFIRMED" && t[key]).map((t) => [t[key], t]),
  );
  const byAddress = answering("INCOMING", "counterparty");
  // An outgoing payment answers a request received by the mailbox its handoff
  // went to: anyone can pair the request's address with a mailbox of their own.
  // A record goes with a payment only when the match is unambiguous: one
  // payment to its mailbox, and one request paid there.
  const paymentsTo = new Map();
  for (const t of transfers) {
    if (t.direction === "OUTGOING" && t.status !== "PRECONFIRMED" && t.recipientMailbox) {
      paymentsTo.set(t.recipientMailbox, [...(paymentsTo.get(t.recipientMailbox) ?? []), t]);
    }
  }
  const paidThere = new Map();
  for (const r of received) {
    if (r.state === "paid" && r.mailbox) paidThere.set(r.mailbox, (paidThere.get(r.mailbox) ?? new Set()).add(r.hash));
  }
  // Of all the payments to the mailbox, where they were counted: one shown
  // here may be the later of two, the other gone from the list.
  const paymentOf = (r) => {
    const payments = paymentsTo.get(r.mailbox) ?? [];
    const all = mailboxPayments ? mailboxPayments[r.mailbox] ?? 0 : payments.length;
    return payments.length === 1 && all === 1 && paidThere.get(r.mailbox)?.size === 1 ? payments[0] : undefined;
  };
  for (const r of sent) {
    const name = r.contact_name ?? "a contact";
    const row = {
      id: `to-${r.hash}`, kind: "sent", request: r.request, address: r.address ?? null, hash: r.hash, marker: r.hash, contact: r.contact, name, state: r.state,
      amount: r.amount ?? null, memo: r.memo ?? "", created: isoTime(r.created) ?? isoTime(r.changed_at) ?? new Date(0).toISOString(),
    };
    const payment = r.state === "paid" ? byAddress.get(r.address) : undefined;
    if (payment) paid[payment.id] = { name, memo: row.memo, kind: "sent" };
    if (SETTLED.has(r.state) && hide.has(r.hash)) continue;
    rows.push({ ...row, payment: payment?.id ?? null });
  }
  const listed = new Map(requested.map((q) => [q.id, q]));
  // The records each outgoing payment paid, by payment id.
  const answered = new Map();
  for (const r of received) {
    const q = listed.get(r.id);
    listed.delete(r.id);
    // A removed contact's records keep its id but no name, and none is open.
    const name = r.contact_name ?? q?.fromName ?? "Someone";
    // The record says how the request stands: paying it settles the record
    // with the payment. A listing's `paid` says only that some payment went
    // to its mailbox, such as one of an earlier request on the same card.
    const state = r.state;
    if (SETTLED.has(state) && hiddenReceived(r.id, r.hash)) continue;
    const payment = state === "paid" && r.mailbox ? paymentOf(r) : undefined;
    if (payment) {
      const records = answered.get(payment.id) ?? [];
      records.push({ contact: r.contact, name, memo: r.memo ?? "" });
      answered.set(payment.id, records);
    }
    rows.push({
      id: `from-${r.id}`, kind: "received", hash: r.hash, marker: r.id, contact: r.contact, state,
      name, request: q?.request ?? null, address: q?.address ?? null, mailbox: r.mailbox ?? null,
      amount: r.amount ?? null, memo: r.memo ?? "", created: isoTime(r.received) ?? isoTime(r.changed_at) ?? new Date(0).toISOString(),
      payment: payment?.id ?? null,
    });
  }
  // A payment is labelled with the one contact whose requests it paid, when
  // the wallet recorded it went to that contact, or with none (and with
  // their message only where they share it).
  for (const [id, records] of answered) {
    const [first] = records;
    const payee = transfers.find((t) => t.id === id)?.payee;
    const one = records.every((r) => r.contact === first.contact) && payee === first.contact;
    const memo = records.every((r) => r.memo === first.memo) ? first.memo : "";
    paid[id] = { name: one ? first.name : null, memo, kind: "received" };
  }
  // Listed requests the wallet has no record of yet.
  for (const q of listed.values()) {
    rows.push({
      id: `from-${q.id}`, kind: "received", hash: q.hash, marker: q.id, contact: q.from, state: "open",
      name: q.fromName ?? "A contact", request: q.request, address: q.address ?? null, mailbox: null, amount: q.amount ?? null, memo: q.memo ?? "", created: q.created,
      payment: null,
    });
  }
  const shown = rows.map((row) => ({ ...row, ...outcome(row) }));
  shown.sort((a, b) => (a.created < b.created ? 1 : a.created > b.created ? -1 : 0));
  return { rows: shown, paid };
}

// The row's title: who asked whom, or that the contact deleted it (declined
// one sent to it, or took back one it sent). A paid one reads as it did
// open, its label saying Paid: the payment's own row says who paid.
export function requestTitle(row) {
  if (row.kind === "received") return row.state === "cancelled" ? `${row.name} deleted their request` : `${row.name} requests`;
  if (row.state === "declined") return `${row.name} deleted your request`;
  return `You asked ${row.name}`;
}

// The meta line without its time: how it ended if unpaid, and its message.
export function requestMeta(row) {
  return [row.phrase, row.memo].filter(Boolean).join(" · ");
}

// The requests introductions carried that this wallet paid, as Activity
// rows, each once by its signed request's hash, whichever card carried it,
// as the wallet records it: those the wallet kept once their introduction
// was dismissed as settled (`records`, `paid_introduced_requests`), which
// come first, and those it lists paid in an introduction not dismissed yet
// (`introductions`, each request's `paid`), such as another sender's forward
// still listed for an unpaid request beside it. Its `id` is the hash alone,
// so a row read from another card once the wallet records it is the same
// row, still open if it was. Each `{ id,
// card, hash, mailbox, amount, memo, created, paidAt, payments }`: `card`
// the introducer's card mailbox, `created` when it was posted and `paidAt`
// when it was paid (ISO times; `paidAt` null until it is recorded),
// `payments` the ids of the payments that paid it, as the history's rows
// name them.
export function paidIntroducedRows({ introductions = [], records = [] }) {
  const rows = new Map();
  const add = (card, r, paidAt) => {
    if (rows.has(r.hash)) return;
    const id = `introduced-paid:${r.hash}`;
    rows.set(r.hash, {
      id, card, hash: r.hash, mailbox: r.mailbox ?? null, amount: r.amount ? Number(r.amount) : null, memo: r.memo ?? "",
      created: isoTime(r.timestamp) ?? new Date(0).toISOString(), paidAt, payments: (r.payments ?? []).map(String),
    });
  };
  for (const r of records) add(r.card, r, isoTime(r.paid_at));
  for (const introduction of introductions) {
    for (const r of introduction.requests ?? []) if (r.paid) add(introduction.mailbox, r, null);
  }
  return [...rows.values()];
}
