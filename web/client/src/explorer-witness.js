import { compactEntryBytes, compactEntryHex } from "./explorer-data.js";

// Map the logical publication bytes to the actual carrier item. A script's
// push opcodes and lengths occupy gaps between these runs. Use the offsets
// from the parsed transaction, including when a push uses a longer encoding.
function payloadRuns(bundle, hex) {
  if (bundle.carrier === "annex") return hex.startsWith("5000") ? [{ start: 2, end: hex.length / 2 }] : [];
  if (bundle.carrier !== "witness" || !Array.isArray(bundle.framing)) return [];
  const runs = [];
  let last = 0;
  for (const part of bundle.framing) {
    if (part?.kind !== "data") continue;
    const { offset, bytes } = part;
    if (!Number.isSafeInteger(offset) || !Number.isSafeInteger(bytes) || bytes < 0 ||
        offset <= last || offset + bytes > hex.length / 2) return [];
    if (bytes) runs.push({ start: offset, end: offset + bytes });
    last = offset + bytes;
  }
  return runs;
}

// Walk the published layout in wire order. Searching for entry bytes would
// also find an identical run in another entry, an XMSS signature or a header.
// Offsets in this step exclude the Bitcoin framing. The nullifier identifying
// a candidate is still the node's claim, matched to the local wallet digest.
function entryPositions(bundle, payload, mine) {
  const batch = bundle.kind === "batch";
  const blocks = batch ? bundle.blocks : [bundle];
  if (!Array.isArray(blocks) || !blocks.length) return [];
  let pos = batch ? 40 : 128; // first ordinal + response, or publisher + signature + response
  const positions = [];
  for (const block of blocks) {
    // A carried block prefixes its group bytes with a little-endian u32.
    let bodyEnd;
    if (batch) {
      const bytes = payload.slice(2 * pos, 2 * (pos + 4)).match(/../g);
      if (bytes?.length !== 4) return [];
      pos += 4;
      bodyEnd = pos + parseInt(bytes.reverse().join(""), 16);
    }
    if (!Array.isArray(block?.groups) || !block.groups.length) return [];
    for (const group of block.groups) {
      if (!Array.isArray(group?.sigils) || group.sigils.length !== group.count || group.count < 1 || group.count > 255) return [];
      const countHex = group.count.toString(16).padStart(2, "0");
      if (group.anchor?.length !== 16 || !payload.startsWith(group.anchor + countHex, 2 * pos)) return [];
      pos += 9;
      for (const sigil of group.sigils) {
        const record = compactEntryHex(sigil);
        if (!record || !payload.startsWith(record, 2 * pos)) return [];
        if (mine.has(sigil.nullifier)) positions.push({ nullifier: sigil.nullifier, start: pos, end: pos + compactEntryBytes });
        pos += compactEntryBytes;
      }
    }
    if (!batch) continue;
    if (pos !== bodyEnd || block.root?.length !== 64 || typeof block.signature !== "string" || !block.signature.length) return [];
    const trailer = block.root + block.signature;
    if (trailer.length % 2 || !payload.startsWith(trailer, 2 * pos)) return [];
    pos += trailer.length / 2;
  }
  return pos * 2 === payload.length ? positions : [];
}

// Sorted, half-open byte spans within witness_hex. A sigil split across
// pushes has multiple spans. Copying the witness slice from its first start
// to its last end includes the intervening push headers, as a BTC explorer
// displays them. The walk advances monotonically through entries and pushes.
export function witnessMatches(bundle, mine) {
  const hex = bundle?.witness_hex;
  if (!mine.size || typeof hex !== "string" || hex.length % 2 || !/^[0-9a-f]+$/.test(hex) ||
      !Number.isSafeInteger(bundle.witness_index) || bundle.witness_index < 0 ||
      (bundle.kind !== "bundle" && bundle.kind !== "batch")) return [];
  const runs = payloadRuns(bundle, hex);
  if (!runs.length) return [];
  const payload = runs.map(({ start, end }) => hex.slice(start * 2, end * 2)).join("");
  const positions = entryPositions(bundle, payload, mine);
  let runIndex = 0;
  let logicalStart = 0;
  return positions.map(({ nullifier, start, end }) => {
    const spans = [];
    while (logicalStart < end) {
      const run = runs[runIndex];
      const logicalEnd = logicalStart + run.end - run.start;
      if (logicalEnd > start) {
        spans.push({
          start: run.start + Math.max(0, start - logicalStart),
          end: run.start + Math.min(end, logicalEnd) - logicalStart,
        });
      }
      if (logicalEnd > end) break; // The next entry can begin in the same push.
      logicalStart = logicalEnd;
      runIndex++;
    }
    return { nullifier, spans };
  });
}
