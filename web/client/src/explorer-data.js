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
  return ["batch", "bundle"].includes(payload?.kind) && payload.verification !== "verified"
    ? "Decoded DA payload. Signatures and ledger acceptance have not been verified."
    : null;
}

// Nullifier membership identifies a local key only. The other bytes from a
// raw DA payload remain claims until an accepted source verifies them.
export function sigilTokens(sigil, mine, anchored, verified) {
  if (!mine.has(sigil.nullifier)) {
    const whole = sigil.nullifier + sigil.commitment + (anchored ? sigil.anchor : "") + sigil.signature;
    return [{ key: `o-${sigil.nullifier}`, hex: whole, head: 6, tail: 0, title: "Encoded sigil", meaning: "A key, state commitment and signature encoded in the payload." }];
  }
  return [
    { key: `n-${sigil.nullifier}`, hex: sigil.nullifier,
      title: verified ? "Your sigil's nullifier" : "Matching wallet key (unverified)",
      meaning: verified ? "The key your account spent." : "The encoded key matches a key in this browser's wallet history. This does not authenticate the other fields." },
    { key: `c-${sigil.nullifier}`, hex: sigil.commitment,
      title: verified ? "Your state commitment" : "Claimed state commitment",
      meaning: verified ? "Hides your account's new state." : "Unverified commitment bytes from the payload; not evidence of this wallet's state." },
    ...(anchored ? [{ key: `a-${sigil.nullifier}`, hex: sigil.anchor, title: "Encoded anchor", meaning: "The ledger root named by these bytes." }] : []),
    { key: `s-${sigil.nullifier}`, hex: sigil.signature,
      title: verified ? "Your sigil's signature" : "Claimed sigil signature",
      meaning: verified ? "Your account's signature with the spent key." : "Unverified signature bytes; a matching key does not establish that this wallet signed them." },
  ];
}

export function payloadSigils(payload) {
  if (!payload) return [];
  if (payload.kind === "batch") return payload.blocks.flatMap((block) => block.sigils);
  if (payload.kind === "block") return payload.sigils;
  return payload.groups.flatMap((group) => group.sigils);
}

export function sigilParts(nullifier, payload) {
  const key = { key: "key", hex: nullifier, title: "Wallet signing key", meaning: "A key recorded in this browser's wallet history." };
  const sigil = payloadSigils(payload).find((s) => s.nullifier === nullifier);
  if (!sigil) return [key];
  const verified = payload.kind === "block" || payload.verification === "verified";
  return [
    { key: "anchor", hex: sigil.anchor, title: "Encoded anchor", meaning: "The ledger root named by these bytes." },
    key,
    { key: "commitment", hex: sigil.commitment,
      title: verified ? "Your state commitment" : "Claimed state commitment",
      meaning: verified ? "Hides your account's new state." : "Unverified commitment bytes; a matching key does not establish this wallet's state." },
    { key: "nonce", hex: sigil.signature.slice(0, 64),
      title: verified ? "Signature nonce (R)" : "Claimed signature nonce (R)",
      meaning: verified ? "The first half of the signature." : "Unverified bytes from the claimed signature." },
    { key: "s", hex: sigil.signature.slice(64),
      title: verified ? "Signature (s)" : "Claimed signature (s)",
      meaning: verified ? "The second half of the signature." : "Unverified bytes; not evidence that this wallet signed the commitment." },
  ];
}

// A little-endian integer of `bytes` bytes as hex, as it is encoded.
const le = (n, bytes) => BigInt(n).toString(16).padStart(bytes * 2, "0").match(/../g).reverse().join("");

// The payload's own parts, in order. Another account's sigil shows its first
// bytes; this browser's own are shown field by field. A bundle (L1
// sequencing) is the publisher's key and signature, then its anchor groups; a
// batch (validator sequencing) is its tag and count, then each block as
// `blockParts` lays it out; a block alone is one the validator signed that
// no batch carries yet, with no framing around it.
export function bundleParts(payload, mine, formatDigits = (n) => Number(n).toLocaleString("en-US").replace(/,/g, "\u2009")) {
  if (payload.kind === "batch") {
    return [
      { key: "batch", text: payload.tag, title: "Batch tag", meaning: "Marks a batch of the validator's blocks, so it can never be read as a bundle." },
      { key: "count", text: le(payload.count, 2), title: "Block count", meaning: "How many consecutive blocks this batch carries." },
      ...payload.blocks.flatMap((block) => blockParts(block, mine, payload.verification === "verified", formatDigits)),
    ];
  }
  if (payload.kind === "block") return blockParts(payload, mine, true, formatDigits);
  const bundle = payload;
  const parts = [
    { key: "publisher", hex: bundle.publisher, title: "Publisher key", meaning: "The publisher key encoded in this payload; raw decoding does not verify ownership." },
    { key: "signature", hex: bundle.signature, title: "Bundle signature", meaning: "Claimed publisher signature bytes; raw decoding does not verify them." },
  ];
  bundle.groups.forEach((group, g) => {
    parts.push({ key: `anchor-${g}`, hex: group.anchor, title: "Anchor", meaning: "The ledger root these sigils were made against." });
    parts.push({ key: `count-${g}`, text: group.count.toString(16).padStart(2, "0"), title: "Sigil count", meaning: "How many sigils share this anchor." });
    group.sigils.forEach((sigil) => parts.push(...sigilTokens(sigil, mine, false, payload.verification === "verified")));
  });
  return parts;
}

// A validator-sequenced block as it is encoded in a batch: ordinal,
// publisher, sigil count, the sigils (each key, commitment, anchor and
// signature), the root and the validator's signature over it.
function blockParts(block, mine, verified, formatDigits) {
  const o = block.ordinal;
  return [
    { key: `ord-${o}`, text: le(block.ordinal, 8), title: `Block ${formatDigits(block.ordinal)}`, meaning: "The ordinal encoded in the block. Raw DA decoding alone does not establish acceptance." },
    { key: `pub-${o}`, hex: block.publisher, title: "Publisher key", meaning: verified ? "The publisher that submitted this accepted block's sigils." : "The publisher key encoded in this block; raw decoding does not authenticate it." },
    { key: `cnt-${o}`, text: le(block.count, 2), title: "Sigil count", meaning: "How many sigils this block holds." },
    ...block.sigils.flatMap((sigil) => sigilTokens(sigil, mine, true, verified)),
    { key: `root-${o}`, hex: block.root, title: "Ledger root", meaning: verified ? "The ledger root after this accepted block." : "The claimed ledger root after this block. Raw DA decoding does not verify its signature or acceptance." },
    { key: `sig-${o}`, hex: block.signature, title: "Validator's signature", meaning: verified ? "The validator signature checked for this accepted block." : "Claimed validator signature bytes. Raw DA decoding does not verify them." },
  ];
}
