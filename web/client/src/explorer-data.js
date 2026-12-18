// Status, blocks and pending are each applied the moment they answer, so a
// slow or failed one holds back neither of the others. A successful stateful
// block refresh must be applied even when status or pending fails: its
// history cursor or catch-up range has already advanced. Keep all reads
// settled before the hook releases its poll guard. `signal` goes with every
// request, so the hook can abandon a poll (see `useExplorer`).
export async function refreshExplorer({ get, refreshBlocks, loaded, signal, onStatus, onBlocks, onPending }) {
  const results = await Promise.allSettled([
    get("/status", signal).then(onStatus),
    refreshBlocks(loaded, signal).then(onBlocks),
    get("/pending", signal).then(onPending),
  ]);
  const failed = results.find((result) => result.status === "rejected");
  if (failed) throw failed.reason;
}

// A poll reads at most two pages, regardless of how much history was opened.
// Older rows stay visible and are refreshed in rotation. If the tip jumped
// past a page, stage the new range until pagination connects it to the loaded
// tip; don't silently skip blocks or drain the gap in one unbounded poll.
export function createBlockRefresh(get, pageSize) {
  let historyBefore;
  let catchup;
  // Every read settles before this refresh changes its cursors, so one ended
  // by `signal` (or a timeout) leaves them where they were.
  const reader = (signal) => (before) => get(`/blocks?limit=${pageSize}${before == null ? "" : `&before=${before}`}`, signal);
  const merge = (loaded, page, before, oldest) => {
    const bottom = page.at(-1)?.number ?? oldest;
    return [
      ...loaded.filter((b) => b.number < bottom || (before != null && b.number >= before)),
      ...page.filter((b) => b.number >= oldest),
    ].sort((a, b) => b.number - a.number);
  };
  return async (loaded, signal) => {
    const read = reader(signal);
    let requests = 0;
    const oldest = loaded.at(-1)?.number;
    let blocks = loaded;
    let head;
    if (!catchup) {
      head = await read();
      requests++;
      if (!loaded.length || !head.length) {
        historyBefore = head.at(-1)?.number;
        return { blocks: head, catchingUp: false };
      }
      if (head.at(-1).number > loaded[0].number) {
        catchup = { rows: head, before: head.at(-1).number, boundary: loaded[0].number };
      } else {
        blocks = merge(loaded, head, undefined, oldest);
      }
    }
    if (catchup) {
      while (requests < 2) {
        const page = await read(catchup.before);
        requests++;
        if (!page.length || page.at(-1).number >= catchup.before) {
          catchup = undefined;
          throw new Error("Newer block history could not be connected; retrying");
        }
        catchup.rows.push(...page);
        catchup.before = page.at(-1).number;
        if (catchup.before <= catchup.boundary) {
          blocks = merge(loaded, catchup.rows, undefined, oldest);
          catchup = undefined;
          return { blocks, catchingUp: false };
        }
      }
      return { blocks: loaded, catchingUp: true };
    }
    // A short page may have hit the byte budget, not the end of history.
    // Rotate from its returned cursor and clamp additions at the opened floor.
    const headBottom = head.at(-1).number;
    if (historyBefore == null || historyBefore <= oldest || historyBefore > headBottom) historyBefore = headBottom;
    if (historyBefore > oldest) {
      const before = historyBefore;
      const page = await read(before);
      if (page.length && page.at(-1).number >= before) throw new Error("Block pagination did not advance");
      blocks = merge(blocks, page, before, oldest);
      historyBefore = page.at(-1)?.number;
    }
    return { blocks, catchingUp: false };
  };
}

// `/pending` lists a bounded part of what the publisher holds: the first
// queued nullifiers and the oldest bundles in flight, with a count of each.
// `count` is the sigils known to be pending: exact for the queue, and a lower
// bound (`atLeast`) when bundles were left out, since their sizes are not
// given. `partial` says some pending nullifier is not listed, so one absent
// from the lists is not thereby known to have landed. Before the first answer
// (`unread`) nothing is listed at all, which is partial too.
// What tells one listed bundle from another: the digest of its signed bytes.
// Two bundles in flight can open with the same nullifier, a sigil whose
// anchor expired and its replacement, so that cannot. A node from before
// bundles had an id never lists two such bundles.
export function pendingBundleKey(bundle) {
  return bundle.id ?? bundle.nullifiers[0];
}

// The nullifiers a listed bundle carries that can still land. A sigil whose
// anchor expired stays in its signed bundle, which is shown as it is, but it
// is not pending: its replacement may be queued, in flight or landed. A node
// from before `expired` lists none.
export function pendingLive(bundle) {
  const expired = new Set(bundle.expired ?? []);
  return expired.size ? bundle.nullifiers.filter((n) => !expired.has(n)) : bundle.nullifiers;
}

// How the publisher's lists bear on a wallet's keys. `queued` and `flying`
// hold what can still land, for what is shown: the queue lists only such
// sigils, a bundle also those that expired in it. `listed` holds every
// nullifier the lists name, expired ones too: the publisher already says it
// holds those, so asking the server about one would only tell it which
// wallet the key belongs to, and no lookup is sent for it. `landed` is where
// the server, unasked, puts the replacement of an expired one.
export function pendingKeys(pending) {
  const queued = pending.queued ?? [];
  const { bundles } = pendingSummary(pending);
  return {
    queued: new Set(queued),
    flying: new Set(bundles.flatMap(pendingLive)),
    listed: new Set([...queued, ...bundles.flatMap((bundle) => bundle.nullifiers)]),
    landed: pending.landed ?? {},
  };
}

// What to say of a wallet key no block shown here holds. A key the lists
// name only as expired is expired, unless the lists are cut short: its
// replacement may then be queued or in a bundle that is not listed, so
// nothing is known of it yet.
export function pendingState({ queued, flying, listed }, nullifier, partial) {
  if (flying.has(nullifier)) return "In the mempool";
  if (queued.has(nullifier)) return "Preconfirmed";
  if (partial) return "Not located yet";
  return listed.has(nullifier) ? "Expired" : "Not landed yet";
}

// A block listing or saved lookup can describe an earlier use of the key.
// For a listed key, only the publisher identifies its landed replacement.
export function walletPublication(keys, nullifier, loaded, lookup, sequencing) {
  if (keys.listed.has(nullifier)) {
    if (keys.queued.has(nullifier) || keys.flying.has(nullifier)) return undefined;
    return publicationPosition(keys.landed[nullifier], sequencing);
  }
  return loaded[nullifier] ?? lookup.position(nullifier, sequencing);
}

// Whether a row stands open, so that its publication is read. A row the
// reader opened does. The row a wallet link opens by itself does too, except
// when its location is the one `/pending` gave for an expired key's
// replacement: reading that publication would name its transaction, and
// with it the key, to the server without the reader having asked for it.
export function standsOpen(nullifier, open, chosen, shared) {
  return open === nullifier && (chosen === nullifier || !shared);
}

export function pendingSummary(pending) {
  const queued = pending.queued ?? [];
  const bundles = pending.in_flight ? [pending.in_flight, ...(pending.additional_in_flight ?? [])] : [];
  const queuedCount = Math.max(pending.queued_count ?? 0, queued.length);
  const atLeast = (pending.in_flight_count ?? 0) > bundles.length;
  return {
    bundles,
    count: queuedCount + bundles.reduce((count, bundle) => count + pendingLive(bundle).length, 0),
    atLeast,
    partial: Boolean(pending.unread) || atLeast || queuedCount > queued.length,
  };
}

// Ask where each nullifier was published, one request at a time. `stopped`
// is consulted before every request, so a caller whose reason for asking has
// lapsed while one was in the air sends no further nullifier.
export async function readPublications(lookup, nullifiers, stopped, onRead) {
  for (const nullifier of nullifiers) {
    if (stopped()) return;
    if (await lookup.read(nullifier)) onRead();
  }
}

// Keep raw lookup answers: sequencing mode may still be loading when a
// response arrives. Only the current mode decides how a cached answer is shown.
export function createPublicationLookup(get) {
  const asked = new Set();
  const locations = new Map();
  return {
    async read(nullifier) {
      if (asked.has(nullifier)) return false;
      asked.add(nullifier);
      const location = await get(`/publication/${nullifier}`).catch(() => null);
      if (!location) return false;
      locations.set(nullifier, location);
      return true;
    },
    position(nullifier, sequencing) {
      return publicationPosition(locations.get(nullifier), sequencing);
    },
  };
}

// /publication's number counts DA landings. It is never an L2 ordinal.
// An unknown mode must not silently interpret it as an L1 block number.
export function publicationPosition(location, sequencing) {
  return location && { txid: location.txid, height: location.height, ...(sequencing === "l1" ? { number: location.number } : {}) };
}

export function publicationNotice(payload) {
  return ["block", "batch", "bundle"].includes(payload?.kind)
    ? "Server-supplied publication. This browser has not verified its signatures or ledger acceptance."
    : null;
}

// The wallet caches the nullifier digest. The distinct public key it is
// derived from occupies the first 32 bytes of the on-chain entry.
export const compactEntryBytes = 112;
export function compactEntryHex(sigil) {
  if (!sigil) return null;
  const fields = [sigil.pubkey, sigil.commitment, sigil.nonce];
  if (!fields.every((hex) => typeof hex === "string" && /^[0-9a-f]{64}$/.test(hex))) return null;
  if (typeof sigil.tag !== "string" || !/^[0-9a-f]{32}$/.test(sigil.tag)) return null;
  return sigil.pubkey + sigil.commitment + sigil.nonce + sigil.tag;
}

function groupBytes(groups) {
  return groups.reduce((n, group) => n + 9 + compactEntryBytes * group.count, 0);
}

export function sigilTokens(sigil, mine, anchored) {
  if (!mine.has(sigil.nullifier)) {
    const wire = !anchored && compactEntryHex(sigil);
    const reported = sigil.nullifier + sigil.commitment + (anchored ? sigil.anchor : "") + (sigil.nonce ?? sigil.signature);
    return [{ key: `o-${sigil.nullifier}`, hex: wire || reported, head: 6, tail: 0,
      title: wire ? "Encoded sigil" : "Reported sigil fields",
      meaning: wire ? "The encoded public key, commitment, signature nonce and tag." : "The reported nullifier, commitment and authorization fields. The nullifier is a digest of the signing public key." }];
  }
  return [
    { key: `n-${sigil.nullifier}`, hex: sigil.pubkey ?? sigil.nullifier,
      title: sigil.pubkey ? "Reported signing public key" : "Matching wallet nullifier",
      meaning: "The reported nullifier matches this browser's wallet history. This does not authenticate the other fields." },
    { key: `c-${sigil.nullifier}`, hex: sigil.commitment,
      title: "Claimed state commitment",
      meaning: "Unverified commitment bytes from the payload; not evidence of this wallet's state." },
    ...(anchored ? [{ key: `a-${sigil.nullifier}`, hex: sigil.anchor, title: "Encoded anchor", meaning: "The leaf count of the ledger the sigil was made against, 8 bytes little-endian." }] : []),
    { key: `s-${sigil.nullifier}`, hex: sigil.nonce ?? sigil.signature,
      title: sigil.nonce ? "Claimed signature nonce (R)" : "Claimed sigil signature",
      meaning: "Unverified signature bytes; a matching key does not establish that this wallet signed them." },
    ...(sigil.tag ? [{ key: `t-${sigil.nullifier}`, hex: sigil.tag, title: "Sigil tag", meaning: "The 16-byte tag encoded in this entry." }] : []),
  ];
}

export function payloadSigils(payload) {
  if (!payload) return [];
  if (payload.kind === "batch") return payload.blocks.flatMap((block) => block.groups.flatMap((group) => group.sigils));
  if (payload.kind === "block") return payload.sigils;
  return payload.groups.flatMap((group) => group.sigils);
}

export function sigilParts(nullifier, payload) {
  const key = { key: "key", hex: nullifier, title: "Wallet nullifier", meaning: "The public-key digest recorded in this browser's wallet history." };
  const sigil = payloadSigils(payload).find((s) => s.nullifier === nullifier);
  if (!sigil) return [key];
  return [
    { key: "anchor", hex: sigil.anchor, title: "Encoded anchor", meaning: "The leaf count of the ledger the sigil was made against, 8 bytes little-endian." },
    key,
    ...(sigil.pubkey ? [{ key: "pubkey", hex: sigil.pubkey, title: "Reported signing public key", meaning: "The public key encoded in the entry the node associated with this nullifier." }] : []),
    { key: "commitment", hex: sigil.commitment,
      title: "Claimed state commitment",
      meaning: "Unverified commitment bytes; a matching key does not establish this wallet's state." },
    { key: "nonce", hex: sigil.nonce ?? sigil.signature.slice(0, 64),
      title: "Claimed signature nonce (R)",
      meaning: "Unverified bytes from the claimed signature." },
    ...(sigil.signature ? [{ key: "s", hex: sigil.signature.slice(64),
      title: "Claimed signature (s)",
      meaning: "Unverified bytes; not evidence that this wallet signed the commitment." }] : []),
    ...(sigil.tag ? [{ key: "tag", hex: sigil.tag, title: "Sigil tag", meaning: "The 16-byte tag encoded in this entry." }] : []),
  ];
}

// A little-endian integer of `bytes` bytes as hex, as it is encoded.
const le = (n, bytes) => BigInt(n).toString(16).padStart(bytes * 2, "0").match(/../g).reverse().join("");

// The payload's own parts, in order. Another account's sigil shows its first
// bytes; matching wallet keys are shown field by field. A bundle (L1
// sequencing) is the publisher's key, signature and aggregate response, then
// its anchor groups; a batch (validator sequencing) is its first block's
// ordinal and the one aggregate response over all its sigils, then each block
// as `carriedBlockParts` lays it out; a block alone is the server's view of a
// ledger block with no carrier framing. No response is authenticated here.
export function bundleParts(payload, mine, formatDigits = (n) => Number(n).toLocaleString("en-US").replace(/,/g, "\u2009")) {
  if (payload.kind === "batch") {
    return [
      { key: "first", text: le(payload.blocks[0].ordinal, 8), title: `First block ${formatDigits(payload.blocks[0].ordinal)}`, meaning: "The ordinal of the batch's first block; the blocks after it are numbered in order." },
      { key: "response", hex: payload.response, title: "Aggregate response", meaning: "One BIP 458 response for all sigils of every block in this batch, so they verify only as a whole batch." },
      ...payload.blocks.flatMap((block) => carriedBlockParts(block, mine, formatDigits)),
    ];
  }
  if (payload.kind === "block") return blockParts(payload, mine, formatDigits);
  return bundleBody(payload.publisher, payload.signature, payload.response, payload.groups, mine);
}

// An L1 bundle's publisher key, signature and aggregate response, then its
// anchor groups.
function bundleBody(publisher, signature, response, groups, mine) {
  return [
    { key: "publisher", hex: publisher, title: "Publisher key", meaning: "The publisher key encoded in this payload; raw decoding does not verify ownership." },
    { key: "signature", hex: signature, title: "Bundle signature", meaning: "Claimed publisher signature bytes; raw decoding does not verify them." },
    { key: "response", hex: response, title: "Aggregate response", meaning: "One BIP 458 response for all sigils in this bundle." },
    ...groupParts(groups, mine, ""),
  ];
}

// Anchor groups, as an L1 bundle and a validator-sequenced block's body
// both encode them: each anchor, its sigil count, then its sigils.
function groupParts(groups, mine, prefix) {
  const parts = [];
  groups.forEach((group, g) => {
    parts.push({ key: `${prefix}anchor-${g}`, hex: group.anchor, title: "Anchor", meaning: "The leaf count of the ledger these sigils were made against, 8 bytes little-endian." });
    parts.push({ key: `${prefix}count-${g}`, text: group.count.toString(16).padStart(2, "0"), title: "Sigil count", meaning: "How many sigils share this anchor." });
    group.sigils.forEach((sigil, i) => {
      for (const token of sigilTokens(sigil, mine, false)) {
        parts.push({ ...token, key: `${token.key}-${prefix}${g}-${i}` });
      }
    });
  });
  return parts;
}

// A validator-sequenced block as a batch carries it: its body's length, the
// body (its anchor groups alone: no publisher key, signature or response),
// the ledger root after the block, and the validator's signature over the
// block (its network, ordinal, body and root). Under validator sequencing
// the validator is the publisher, so that signature is the only one.
function carriedBlockParts(block, mine, formatDigits) {
  const o = block.ordinal;
  return [
    { key: `len-${o}`, text: le(groupBytes(block.groups), 4), title: `Block ${formatDigits(o)}`, meaning: "The length of the block's body. Raw DA decoding alone does not establish acceptance." },
    ...groupParts(block.groups, mine, `${o}-`),
    { key: `root-${o}`, hex: block.root, title: "Ledger root", meaning: "The claimed ledger root after this block. This browser has not verified its signature or acceptance." },
    { key: `sig-${o}`, hex: block.signature, title: "Validator's signature", meaning: "Claimed validator signature over this block, the only signature over it: its network, its ordinal, its body and its root. This browser has not verified it." },
  ];
}

// A validator-sequenced block as the server reports it: ordinal, sigil
// count, the sigils (each key, commitment, anchor and signature), the root
// and the validator's signature over the block.
function blockParts(block, mine, formatDigits) {
  const o = block.ordinal;
  return [
    { key: `ord-${o}`, text: le(block.ordinal, 8), title: `Block ${formatDigits(block.ordinal)}`, meaning: "The ordinal encoded in the block. Raw DA decoding alone does not establish acceptance." },
    { key: `cnt-${o}`, text: le(block.count, 2), title: "Sigil count", meaning: "How many sigils this block holds." },
    ...block.sigils.flatMap((sigil) => sigilTokens(sigil, mine, true)),
    { key: `root-${o}`, hex: block.root, title: "Ledger root", meaning: "The claimed ledger root after this block. This browser has not verified its signature or acceptance." },
    { key: `sig-${o}`, hex: block.signature, title: "Validator's signature", meaning: "Claimed validator signature bytes. This browser has not verified them." },
  ];
}
