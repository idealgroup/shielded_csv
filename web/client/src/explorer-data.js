// Refresh the whole range the reader opened, not just its first page.
export async function refreshBlockPages(get, pageSize, loaded) {
  const blocks = [];
  let before;
  const oldest = loaded.at(-1)?.number;
  do {
    const page = await get(`/blocks?limit=${pageSize}${before == null ? "" : `&before=${before}`}`);
    blocks.push(...page);
    if (!page.length || (oldest == null || page.at(-1).number <= oldest)) break;
    const next = page.at(-1).number;
    if (before != null && next >= before) break;
    before = next;
  } while (true);
  return blocks;
}

// /publication's number counts DA landings. It is never an L2 ordinal.
export function publicationPosition(location) {
  return location && { txid: location.txid, height: location.height };
}

export function rawBatchNotice(payload) {
  return payload?.kind === "batch" && payload.verification !== "verified"
    ? "Decoded DA payload. Validator signatures and ledger acceptance have not been verified."
    : null;
}
