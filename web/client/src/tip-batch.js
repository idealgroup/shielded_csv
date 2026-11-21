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

export function tipBatchTotal(sats, count) {
  if (!/^\d+$/.test(String(sats))) return null;
  const total = Number(sats) * count;
  return Number.isSafeInteger(total) && total > 0 ? total : null;
}

export function readTipBatch(raw) {
  if (raw === null) return null;
  const saved = JSON.parse(raw);
  const batch = saved?.draft;
  if (!(saved?.install === null || typeof saved?.install === "string") ||
      typeof batch?.id !== "string" || !/^[0-9a-f]{32}$/.test(batch.id) ||
      !Array.isArray(batch.recipients) || batch.recipients.length > MAX_TIP_RECIPIENTS ||
      typeof batch.amount !== "number" || tipBatchTotal(batch.amount, batch.recipients.length) === null ||
      !batch.recipients.every((row) => row?.handle && normaliseHandle(row.handle) === row.handle &&
        (row.user_id === undefined || (typeof row.user_id === "string" && /^[0-9]{1,32}$/.test(row.user_id))) &&
        (row.route === "escrow" && row.address === null ||
         row.route === "registered" && typeof row.address === "string" && /^[0-9a-f]{64}$/.test(row.address))) ||
      new Set(batch.recipients.map((row) => row.user_id ?? `@${row.handle}`)).size !== batch.recipients.length) {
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
