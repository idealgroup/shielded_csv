import { transferProgress } from "./transfer-progress.js";
import { isoTime } from "./time-ago.js";

// Map a wallet snapshot to Activity without changing verification candidates.
export function activityHistory({ history, receipt, incoming, failed = [], requests, contacts = [], introductions = [], paidIntroduced = [], sentRequests = [], receivedRequests = [] }, limit = 20) {
  // Handed over by their payers once preconfirmed, verified; not in the
  // balance until their sigils land and the wallet completes their proofs.
  // A payment may have several prepared candidates. Show its latest retained
  // candidate once, preserving all candidates for the wallet's verification.
  const seenIncoming = new Set();
  const announced = [...incoming].reverse().filter((i) => {
    if (seenIncoming.has(i.coin)) return false;
    seenIncoming.add(i.coin);
    return true;
  }).map((i) => ({
    id: `incoming-${i.coin}`,
    coin: i.coin,
    direction: "INCOMING",
    amount: Number(i.amount),
    counterparty: i.address,
    status: "PRECONFIRMED",
    type: "TRANSFER",
    created: i.timestamp ? isoTime(i.timestamp) : null,
    memo: "Not yet in balance",
  }));
  // Handed over, then failed: their sigils are not the first valid entry
  // under their nullifiers. The sender can send each again; one credited
  // later is no longer listed. Newest first, as Activity is.
  const failedIncoming = [...failed].reverse().map((f) => ({
    id: `failed-${f.coin}`,
    coin: f.coin,
    amount: Number(f.amount),
    counterparty: f.address,
  }));
  const transfers = history.map((t) => {
    const incoming = t.direction === "received";
    return {
      id: String(t.id),
      // A payment keeps its coin when its preconfirmed row becomes a
      // wallet transfer with a numeric row ID.
      coin: t.coin,
      direction: incoming ? "INCOMING" : "OUTGOING",
      amount: Number(t.amount),
      status: transferProgress(t, receipt).status,
      // "pending" until the publisher holds the sigil that finalises it.
      confirmation: t.confirmation ?? null,
      courier: t.courier ?? null,
      counterparty: t.counterparty,
      // For a payment made to a request, the mailbox its handoff went to,
      // which names whom it paid: its address alone does not.
      recipientMailbox: t.recipient_mailbox ?? null,
      // The key the sigil finalising a sent payment exposes: public, on
      // chain, and how the explorer finds this wallet's own sigils.
      nullifier: t.nullifier ?? null,
      // A received payment's time: the ledger root of the block carrying the
      // sender's sigil, and the DA transaction once a node located it.
      anchor: t.anchor ?? null,
      txid: t.txid ?? null,
      type: "TRANSFER",
      created: t.timestamp ? isoTime(t.timestamp) : null,
      memo: transferProgress(t, receipt).memo,
      // A withdrawal: the script paid and where the bridge's claim stands.
      withdrawal: t.withdrawal ?? null,
      // A received payment's card from its payer, to add them as a contact.
      payerCard: t.payer_card ?? null,
      // A sent payment's contact as the wallet names it: the one it
      // recorded the payment went to, or the contact whose card it paid.
      payee: t.payee ?? null,
      // The contact a sent payment can be paid again to: the one whose card
      // it paid, current or earlier. None for a payment of a request, whoever
      // `payee` names: a request says who asked, not whose mailbox it is.
      payAgainTo: t.pay_again_to ?? null,
      // A received payment's payer as the wallet names it: the contact that
      // told it it paid, its card key authenticating the handoff, while that
      // one is a contact.
      payer: t.payer ?? null,
      // A payment to the Lightning payout service: the Lightning payment it
      // is and where it stands.
      lightning: t.lightning ?? null,
      // A tip: the X handle the payment tipped, recorded when it was paid.
      tipHandle: t.tip ?? null,
      // A received tip: the X account (its id) the address it paid was
      // handed the names service for, and whether as a claim's payout.
      tipVia: t.tip_via && typeof t.tip_via.account === "string" ? { account: t.tip_via.account, claimed: t.tip_via.claimed === true } : null,
    };
  });
  // Requests contacts sent this wallet, not yet paid or dismissed, as the
  // wallet records them; `from` is the contact whose key authenticated one,
  // and `id` the wallet's name for who asked for what (the request hash and
  // that contact): one request sent by two contacts is two entries.
  // `contested` whether another contact sent one to the same mailbox, which
  // a new payment to it then names nobody of.
  const requested = requests.map((r) => ({
    id: r.id,
    request: r.request,
    hash: r.hash,
    address: r.address,
    from: r.from,
    fromName: r.from_name ?? null,
    amount: r.amount ? Number(r.amount) : null,
    memo: r.memo ?? "",
    created: isoTime(r.timestamp) ?? new Date().toISOString(),
    paid: r.paid,
    contested: Boolean(r.contested),
  }));
  // How many payments went to each mailbox in the whole history, before
  // the limit: a request's payment is told apart among all of them
  // (`contactRequestRows`), not only the ones Activity shows.
  const mailboxPayments = {};
  for (const t of transfers) {
    if (t.direction === "OUTGOING" && t.status !== "PRECONFIRMED" && t.recipientMailbox) {
      mailboxPayments[t.recipientMailbox] = (mailboxPayments[t.recipientMailbox] ?? 0) + 1;
    }
  }
  // A request an introduction carried comes with `paid` and `settled` as
  // the wallet decides them (`introductions`), not read from the history;
  // one paid is kept by the wallet once its introduction is dismissed as
  // settled (`paidIntroduced`, `paid_introduced_requests`).
  return { transfers: [...announced, ...transfers].slice(0, limit), failedIncoming, mailboxPayments, requested, contacts, introductions, paidIntroduced, sentRequests, receivedRequests };
}
