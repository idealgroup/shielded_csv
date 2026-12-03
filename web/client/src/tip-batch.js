import { normaliseHandle } from "./tips.js";

export const MAX_TIP_RECIPIENTS = 25;

// Commas and whitespace separate handles. Keep invalid tokens intact so
// pasted URLs or malformed handles cannot silently become other recipients.
export function parseTipList(text) {
  const handles = new Set();
  const invalid = new Set();
  for (const entry of text.split(/[\s,]+/u).filter(Boolean)) {
    const handle = normaliseHandle(entry);
    if (handle) handles.add(handle);
    else invalid.add(entry);
  }
  return { handles: [...handles], invalid: [...invalid], overLimit: handles.size > MAX_TIP_RECIPIENTS };
}

// The sum of a list's per-recipient amounts (`[{ amount }]`), each a
// positive whole number of sats (or its digits); null when the list is
// empty, any amount is not one, or the sum is not a safe integer.
export function tipBatchTotal(recipients) {
  if (!Array.isArray(recipients) || !recipients.length) return null;
  let total = 0;
  for (const row of recipients) {
    const amount = row?.amount;
    if (!(typeof amount === "number" || typeof amount === "string" && /^\d+$/.test(amount))) return null;
    const sats = Number(amount);
    if (!Number.isSafeInteger(sats) || sats <= 0) return null;
    total += sats;
  }
  return Number.isSafeInteger(total) ? total : null;
}

// A saved list: `{ install, names?, draft: { id, recipients: [{ handle,
// route, address, name?, amount }] } }`, each recipient tipped its own
// `amount` (a positive whole number). Anything else, a draft carrying one
// amount for the whole list included, is refused as unreadable.
export function readTipBatch(raw) {
  if (raw === null) return null;
  const saved = JSON.parse(raw);
  const batch = saved?.draft;
  if (!(saved?.install === null || typeof saved?.install === "string") ||
      !(saved.names === undefined || typeof saved.names === "string") ||
      typeof batch?.id !== "string" || !/^[0-9a-f]{32}$/.test(batch.id) ||
      Object.keys(batch).some((key) => key !== "id" && key !== "recipients") ||
      !Array.isArray(batch.recipients) || batch.recipients.length > MAX_TIP_RECIPIENTS ||
      !batch.recipients.every((row) => typeof row?.amount === "number") ||
      tipBatchTotal(batch.recipients) === null ||
      !batch.recipients.every((row) => row?.handle && normaliseHandle(row.handle) === row.handle &&
        (row.route === "escrow" && row.address === null ||
         row.route === "registered" && typeof row.address === "string" && /^[0-9a-f]{64}$/.test(row.address))) ||
      new Set(batch.recipients.map((row) => row.handle)).size !== batch.recipients.length) {
    throw new Error("Saved tip list could not be read");
  }
  return saved;
}

// Match by payment ID so same-amount tips or later payments to the same
// handle cannot change this batch's delivery status.
export function tipBatchDelivery(ids, history, escrows) {
  const transfers = new Map(history.map((row) => [String(row.id), row]));
  const byPayment = new Map(escrows.map((row) => [String(row.payment), row]));
  return ids.map((id) => {
    const payment = transfers.get(String(id));
    return { escrow: byPayment.get(String(id)), payment };
  });
}
