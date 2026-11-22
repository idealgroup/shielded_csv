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
// the phrase that opens the meta line for a request that ended unpaid, and
// whether the row is greyed out.
function outcome(row) {
  const who = row.name;
  if (row.kind === "sent") {
    if (row.state === "declined") return { label: "Declined", phrase: `Declined by ${who} · never paid`, muted: true };
    if (row.state === "cancelled") return { label: "Cancelled", phrase: "Cancelled · never paid", muted: true };
  } else {
    if (row.state === "dismissed") return { label: "Declined", phrase: "Declined · never paid", muted: true };
    if (row.state === "cancelled") return { label: "Cancelled", phrase: `${who} cancelled · never paid`, muted: true };
  }
  return { label: row.state === "paid" ? "Paid" : "Open", phrase: "", muted: false };
}

// `{ rows, paid }`: `rows` the requests to show, newest first, each `{ id,
// kind: "sent" | "received", state, name, amount, memo, hash, created,
// request (a received one that can be paid), label, phrase, muted }`; `paid` maps the id of a payment among `transfers` that
// answered a sent request to `{ name, memo, kind }`, which labels that payment's
// own row instead of a second row for the request (an incoming payment for
// one sent, an outgoing payment for one received). `requested` is the
// listed incoming requests that can be paid (`request` among them); `hidden`
// the hashes removed from view.
export function contactRequestRows({ sent = [], received = [], requested = [], transfers = [], hidden = [] }) {
  const rows = [];
  const paid = {};
  const hide = new Set(hidden);
  const answering = (direction, key) => new Map(
    transfers.filter((t) => t.direction === direction && t.status !== "PRECONFIRMED" && t[key]).map((t) => [t[key], t]),
  );
  const byAddress = answering("INCOMING", "counterparty");
  // An outgoing payment answers a request received by the mailbox its handoff
  // went to: anyone can pair the request's address with a mailbox of their own.
  const paidMailbox = answering("OUTGOING", "recipientMailbox");
  for (const r of sent) {
    const name = r.contact_name ?? "a contact";
    const row = {
      id: `to-${r.hash}`, kind: "sent", hash: r.hash, contact: r.contact, name, state: r.state,
      amount: r.amount ?? null, memo: r.memo ?? "", created: isoTime(r.created) ?? isoTime(r.changed_at) ?? new Date(0).toISOString(),
    };
    const payment = r.state === "paid" ? byAddress.get(r.address) : undefined;
    if (payment) {
      paid[payment.id] = { name, memo: row.memo, kind: "sent" };
      continue;
    }
    if (SETTLED.has(r.state) && hide.has(r.hash)) continue;
    rows.push(row);
  }
  const listed = new Map(requested.map((q) => [q.hash, q]));
  for (const r of received) {
    const q = listed.get(r.hash);
    listed.delete(r.hash);
    // A listed request this wallet has paid by address may be ahead of its record.
    const state = r.state === "open" && q?.paid ? "paid" : r.state;
    if (SETTLED.has(state) && hide.has(r.hash)) continue;
    const payment = state === "paid" && r.mailbox ? paidMailbox.get(r.mailbox) : undefined;
    if (payment) {
      paid[payment.id] = { name: r.contact_name ?? q?.fromName ?? "A contact", memo: r.memo ?? "", kind: "received" };
      continue;
    }
    rows.push({
      id: `from-${r.hash}`, kind: "received", hash: r.hash, contact: r.contact, state,
      name: r.contact_name ?? q?.fromName ?? "A contact", request: q?.request ?? null,
      amount: r.amount ?? null, memo: r.memo ?? "", created: isoTime(r.received) ?? isoTime(r.changed_at) ?? new Date(0).toISOString(),
    });
  }
  // Listed requests the wallet has no record of yet.
  for (const q of listed.values()) {
    rows.push({
      id: `from-${q.hash}`, kind: "received", hash: q.hash, contact: q.from, state: q.paid ? "paid" : "open",
      name: q.fromName ?? "A contact", request: q.request, amount: q.amount ?? null, memo: q.memo ?? "", created: q.created,
    });
  }
  const shown = rows.map((row) => ({ ...row, ...outcome(row) }));
  shown.sort((a, b) => (a.created < b.created ? 1 : a.created > b.created ? -1 : 0));
  return { rows: shown, paid };
}

// The row's title: who asked whom, or who paid.
export function requestTitle(row) {
  if (row.kind === "received") return `${row.name} requests`;
  return row.state === "paid" ? `${row.name} paid` : `You asked ${row.name}`;
}

// The meta line without its time: how it ended if unpaid, and its message.
export function requestMeta(row) {
  return [row.phrase, row.memo].filter(Boolean).join(" · ");
}
