// The block explorer: the sigils this network's publisher put on the DA
// layer, and nothing that is not already public there. A sigil is an
// ephemeral key (shown as its nullifier), a hiding commitment, an anchor and
// a signature: no amount, address, payer or payee, so none is shown. Landed
// lists the DA blocks whose transactions carried sigils (each transaction a
// link to the DA chain's own explorer, Mutinynet's); Pending, what the
// publisher accepted that no block holds yet, in the mempool or still queued
// with its receipt. A sigil this browser's wallet signed is marked Yours:
// the wallet keeps its sent payments' nullifiers with its cached history,
// on this device only.
//
// Under validator sequencing (`status.sequencing`) the blocks are the
// ledger's own, which exist before any DA block carries them: Blocks lists
// them by ordinal, each Sequenced (signed, in no batch yet), Posted (its
// batch is in the mempool) or L1-confirmed (its batch landed, with how many
// DA blocks since), and opening one lays out the batch that carries it, or
// the block alone until one does.

import { refreshBlockPages, publicationPosition, rawBatchNotice } from "./explorer-data.js";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { createRoot } from "react-dom/client";
import { AnimatePresence, MotionConfig, motion, useReducedMotion } from "motion/react";
import { CopyButton, useCopyToClipboard } from "./components/interior/copy-button";
import { Popover } from "./components/interior/popover";
import { PressDepth } from "./components/interior/press-depth";
import { Tooltip, TooltipGroup } from "./components/interior/tooltip-group";
import { SegmentedControl } from "./components/interior/segmented-control";
import { ValueFlash } from "./components/interior/value-flash";
import { Collapse, FADE, IN, Pane, SPRING, Swap } from "./motion.jsx";
import { TEXT_ACTION, formatDigits } from "./shell.jsx";

const WALLET_ICON = "M200-200v-560 560Zm0 80q-33 0-56.5-23.5T120-200v-560q0-33 23.5-56.5T200-840h560q33 0 56.5 23.5T840-760v100h-80v-100H200v560h560v-100h80v100q0 33-23.5 56.5T760-120H200Zm320-160q-33 0-56.5-23.5T440-360v-240q0-33 23.5-56.5T520-680h280q33 0 56.5 23.5T880-600v240q0 33-23.5 56.5T800-280H520Zm280-80v-240H520v240h280Zm-160-60q25 0 42.5-17.5T700-480q0-25-17.5-42.5T640-540q-25 0-42.5 17.5T580-480q0 25 17.5 42.5T640-420Z";

// A PressDepth that reads as text: no border, no depth.
const GHOST = "h-auto! border-0! px-0! py-0.5!";

const network = JSON.parse(document.getElementById("network").textContent);
const API = network.explorer_api;
// Where a transaction id links: the DA chain's explorer.
const DA_EXPLORER = network.explorer ?? (network.chain === "test" ? "https://mutinynet.com" : null);
const POLL_MS = 10000;
const PAGE = 20;
const tabs = (validator) => [
  { value: "landed", label: validator ? "Blocks" : "Landed" },
  { value: "pending", label: "Pending" },
  { value: "yours", label: "Yours" },
];

// Where a validator-sequenced block stands, as its row says.
function stateLabel(block) {
  switch (block.state) {
    case "sequenced":
      return "Sequenced";
    case "posted":
      return "Posted";
    case "l1_confirmed":
      return `L1-confirmed (${formatDigits(block.confirmations ?? 1)})`;
    default:
      return null;
  }
}

// A little-endian integer of `bytes` bytes as hex, as it is encoded.
const le = (n, bytes) => BigInt(n).toString(16).padStart(bytes * 2, "0").match(/../g).reverse().join("");

async function get(path) {
  const res = await fetch(`${API}${path}`);
  if (res.status === 404) return null;
  if (!res.ok) throw new Error(`${res.status} ${res.statusText}`);
  return res.json();
}

function sigils(n) {
  return `${n} ${n === 1 ? "sigil" : "sigils"}`;
}

// A long hex value as its two ends, the whole of it in a hint and for a
// screen reader; tapping it copies it (Copied shows in its place), and copying a selection that takes in
// any of it copies the whole value (`copyWhole`). `inButton`: shown inside a
// button, which takes the tap itself.
function Short({ hex, head = 8, tail = 6, inButton = false }) {
  const { copy, status } = useCopyToClipboard();
  const text = (
    <span data-full={hex} className="font-mono">
      <span className="sr-only">{hex}</span>
      <span aria-hidden>
        {hex.slice(0, head)}…{tail ? hex.slice(-tail) : ""}
      </span>
    </span>
  );
  return (
    <Tooltip label={<span className="block max-w-[260px] whitespace-normal break-all font-mono">{hex}</span>} contentClassName="max-w-[280px]!">
      {inButton ? (
        text
      ) : (
        <span className="inline-flex">
          <PressDepth depth={0} tilt={2} onClick={() => copy(hex)} aria-label={`Copy ${hex}`} className={`${GHOST} font-mono! text-[1em]! font-normal!`}>
            <Swap id={status === "copied" ? "copied" : "value"}>{status === "copied" ? <span className="font-sans font-semibold">Copied</span> : text}</Swap>
          </PressDepth>
        </span>
      )}
    </Tooltip>
  );
}

// The copy of a selection, each shortened value in it written out whole.
function copyWhole(event) {
  const selection = getSelection();
  if (!selection?.rangeCount) return;
  const range = selection.getRangeAt(0);
  const within = (range.commonAncestorContainer.nodeType === 1 ? range.commonAncestorContainer : range.commonAncestorContainer.parentElement)?.closest("[data-full]");
  const copy = document.createElement("div");
  copy.append(range.cloneContents());
  const shorts = copy.querySelectorAll("[data-full]");
  if (!within && !shorts.length) return;
  for (const el of shorts) el.textContent = el.dataset.full;
  copy.querySelectorAll("[role=tooltip]").forEach((el) => el.remove());
  // Laid out off screen for a moment, so its text keeps its line breaks.
  copy.style.cssText = "position:fixed;left:-9999px;top:0;width:480px";
  document.body.append(copy);
  const text = within ? within.dataset.full : copy.innerText;
  copy.remove();
  event.clipboardData.setData("text/plain", text);
  event.preventDefault();
}
document.addEventListener("copy", copyWhole);

// The nullifiers of the sigils this browser's wallet signed: one per
// finalisation, shared by the payments it carried.
function ownNullifiers() {
  try {
    const { transfers = [] } = JSON.parse(localStorage.getItem("glass_app_cache")) ?? {};
    return [...new Set(transfers.filter((t) => t.direction === "OUTGOING" && t.nullifier).map((t) => t.nullifier))];
  } catch {
    return [];
  }
}

// The state kept when a poll brings nothing new, so nothing re-renders (and
// no row's layout animation measures) every POLL_MS.
const unlessSame = (next) => (prev) => (JSON.stringify(prev) === JSON.stringify(next) ? prev : next);

// One DA block can be listed once per ledger root its bundles were accepted
// under, so a listed block is its DA block and root. A validator-sequenced
// block is its root alone: its DA block comes later and must not remount it.
const blockKey = (block) => (block.state ? block.root : `${block.block_hash}:${block.root}`);

function useExplorer() {
  const loadedRef = useRef([]);
  const polling = useRef(false);
  const [status, setStatus] = useState(null);
  const [blocks, setBlocks] = useState([]);
  const [pending, setPending] = useState({ queued: [], in_flight: null });
  const [more, setMore] = useState(true);
  const [error, setError] = useState("");

  const poll = useCallback(async () => {
    if (polling.current || loading.current) return;
    polling.current = true;
    try {
      const [s, b, p] = await Promise.all([get("/status"), refreshBlockPages(get, PAGE, loadedRef.current), get("/pending")]);
      setStatus(unlessSame(s));
      // Without a publisher here, nothing is pending.
      setPending(unlessSame(p ?? { queued: [], in_flight: null }));
      loadedRef.current = b;
      setBlocks(unlessSame(b));
      setError("");
    } catch (e) {
      setError(`The explorer service did not answer (${e.message})`);
    } finally {
      polling.current = false;
    }
  }, []);

  useEffect(() => {
    poll();
    const timer = setInterval(poll, POLL_MS);
    return () => clearInterval(timer);
  }, [poll]);

  // One page at a time.
  const loading = useRef(false);
  const loadMore = async () => {
    if (loading.current || polling.current) return;
    loading.current = true;
    try {
      const before = blocks[blocks.length - 1]?.number;
      const page = await get(`/blocks?limit=${PAGE}${before ? `&before=${before}` : ""}`);
      setBlocks((loaded) => {
        const merged = [...loaded, ...page.filter((b) => !loaded.some((l) => blockKey(l) === blockKey(b)))];
        loadedRef.current = merged;
        return merged;
      });
      if (page.length === 0) setMore(false);
    } catch (e) {
      setError(`The explorer service did not answer (${e.message})`);
    } finally {
      loading.current = false;
    }
  };

  return { status, blocks, pending, error, more, loadMore };
}

// The whole transaction id, which wraps: it is what a reader compares. As a
// link to the DA chain's explorer it ends in a small arrow.
function TxLink({ txid }) {
  const text = <span className="break-all font-mono">{txid}</span>;
  return DA_EXPLORER ? (
    <PressDepth
      depth={0}
      tilt={2}
      onClick={() => window.open(`${DA_EXPLORER}/tx/${txid}`, "_blank", "noreferrer")}
      aria-label={`Transaction ${txid}, on the DA chain's explorer`}
      wrapperClassName="max-w-full"
      className={`${GHOST} justify-start! text-left text-[12px]! font-medium!`}
    >
      {/* The arrow keeps to the id's last characters, never alone on a line. */}
      <span className="break-all font-mono">
        {txid.slice(0, -4)}
        <span className="whitespace-nowrap">
          {txid.slice(-4)}
          <svg viewBox="0 0 12 12" aria-hidden="true" className="ml-1 inline-block size-[10px] align-baseline" fill="none" stroke="currentColor" strokeWidth="1.6" strokeLinecap="round" strokeLinejoin="round">
            <path d="M3.5 8.5 8.5 3.5M4.5 3.5h4v4" />
          </svg>
        </span>
      </span>
    </PressDepth>
  ) : (
    text
  );
}

// How many of `nullifiers` this wallet signed, if any.
function YoursMark({ nullifiers, mine }) {
  const count = nullifiers.filter((n) => mine.has(n)).length;
  if (!count) return null;
  return <span className="text-[12px] font-semibold">{nullifiers.length === 1 ? "Yours" : `${count} yours`}</span>;
}

// A framed list that scrolls inside, like the wallet's history.
function Frame({ children }) {
  return <div className="no-scrollbar min-h-0 flex-1 overflow-y-auto rounded-[12px] border border-black dark:border-white">{children}</div>;
}

function Empty({ children }) {
  return <p className="px-6 py-10 text-center text-[13px]">{children}</p>;
}

function Row({ children }) {
  return (
    <motion.li layout="position" {...FADE} transition={SPRING} className="border-b border-black px-3.5 py-3 dark:border-white">
      {children}
    </motion.li>
  );
}


// What the bundle is wrapped in on-chain, in order, as tokens to tap. An
// annex wraps it in two bytes; a commit-reveal witness holds it in the pushes
// of the reveal's leaf script, between its signature and its control block.
function framingParts(bundle) {
  let offset = 0;
  return (bundle.framing ?? []).map((part, i) => {
    const key = `f-${i}`;
    switch (part.kind) {
      case "annex_prefix":
        return { key, text: part.hex, title: "Annex prefix", meaning: "Marks a Taproot annex (BIP 341)." };
      case "annex_tag":
        return { key, text: part.hex, title: "Data tag", meaning: "Application data, which Bitcoin ignores." };
      case "signature":
        return { key, hex: part.hex, title: "Reveal signature", meaning: "Signs the reveal's spend of the commit's output, by script path." };
      case "key":
        return { key, hex: part.hex, title: "Script key", meaning: "The key the script's signature check is made against." };
      case "op":
        return { key, text: part.name, title: part.name, meaning: OPS[part.name] };
      case "envelope_tag":
        return { key, text: "glass", title: "Protocol tag", meaning: "Marks the pushes after it as this protocol's data." };
      case "data": {
        const from = offset;
        offset += part.bytes;
        return { key, text: `${part.bytes} B`, title: "Data push", meaning: `Bytes ${from}–${offset} of the bundle, in one push (a push holds at most 520 bytes).` };
      }
      case "control_block":
        return { key, hex: part.hex, title: "Control block", meaning: "Proves the script is the one the commit's Taproot output committed to." };
      default:
        return { key, text: "?", title: "Unknown part", meaning: "A part this explorer does not know." };
    }
  });
}

const OPS = {
  OP_CHECKSIG: "Checks the signature against the key: all of the script Bitcoin runs.",
  OP_FALSE: "Pushes nothing, so the OP_IF after it never runs its body.",
  OP_IF: "Opens a branch that never runs, so the data in it costs nothing to validate.",
  OP_ENDIF: "Closes the branch.",
};

// The payload's own parts, in order. Another account's sigil shows its first
// bytes; this browser's own are shown field by field. A bundle (L1
// sequencing) is the publisher's key and signature, then its anchor groups; a
// batch (validator sequencing) is its tag and count, then each block as
// `blockParts` lays it out; a block alone is one the validator signed that
// no batch carries yet, with no framing around it.
function bundleParts(payload, mine) {
  if (payload.kind === "batch") {
    return [
      { key: "batch", text: payload.tag, title: "Batch tag", meaning: "Marks a batch of the validator's blocks, so it can never be read as a bundle." },
      { key: "count", text: le(payload.count, 2), title: "Block count", meaning: "How many consecutive blocks this batch carries." },
      ...payload.blocks.flatMap((block) => blockParts(block, mine)),
    ];
  }
  if (payload.kind === "block") return blockParts(payload, mine);
  const bundle = payload;
  const parts = [
    { key: "publisher", hex: bundle.publisher, title: "Publisher key", meaning: "The publisher that signed this bundle." },
    { key: "signature", hex: bundle.signature, title: "Bundle signature", meaning: "The publisher's signature over the whole bundle." },
  ];
  bundle.groups.forEach((group, g) => {
    parts.push({ key: `anchor-${g}`, hex: group.anchor, title: "Anchor", meaning: "The ledger root these sigils were made against." });
    parts.push({ key: `count-${g}`, text: group.count.toString(16).padStart(2, "0"), title: "Sigil count", meaning: "How many sigils share this anchor." });
    group.sigils.forEach((sigil) => parts.push(...sigilTokens(sigil, mine, false)));
  });
  return parts;
}

// One sigil as its tokens: another account's by its first bytes, this
// browser's own field by field. In a bundle the anchor is its group's, shown
// once before the group; in a block each sigil carries its own (`anchored`).
function sigilTokens(sigil, mine, anchored) {
  if (!mine.has(sigil.nullifier)) {
    const whole = sigil.nullifier + sigil.commitment + (anchored ? sigil.anchor : "") + sigil.signature;
    return [{ key: `o-${sigil.nullifier}`, hex: whole, head: 6, tail: 0, title: "Another account's sigil", meaning: "Its key, state commitment and signature: nothing in them says whose it is." }];
  }
  return [
    { key: `n-${sigil.nullifier}`, hex: sigil.nullifier, title: "Your sigil's nullifier", meaning: "The key your account spent: it can never be spent again." },
    { key: `c-${sigil.nullifier}`, hex: sigil.commitment, title: "Your state commitment", meaning: "Hides your account's new state." },
    ...(anchored ? [{ key: `a-${sigil.nullifier}`, hex: sigil.anchor, title: "Anchor", meaning: "The ledger root your sigil was made against." }] : []),
    { key: `s-${sigil.nullifier}`, hex: sigil.signature, title: "Your sigil's signature", meaning: "Your account's signature with the spent key." },
  ];
}

// A validator-sequenced block as it is encoded in a batch: ordinal,
// publisher, sigil count, the sigils (each key, commitment, anchor and
// signature), the root and the validator's signature over it.
function blockParts(block, mine) {
  const o = block.ordinal;
  return [
    { key: `ord-${o}`, text: le(block.ordinal, 8), title: `Block ${formatDigits(block.ordinal)}`, meaning: "The ordinal encoded in the block. Raw DA decoding alone does not establish acceptance." },
    { key: `pub-${o}`, hex: block.publisher, title: "Publisher key", meaning: "The publisher that submitted this block's sigils." },
    { key: `cnt-${o}`, text: le(block.count, 2), title: "Sigil count", meaning: "How many sigils this block holds." },
    ...block.sigils.flatMap((sigil) => sigilTokens(sigil, mine, true)),
    { key: `root-${o}`, hex: block.root, title: "Ledger root", meaning: "The claimed ledger root after this block. Raw DA decoding does not verify its signature or acceptance." },
    { key: `sig-${o}`, hex: block.signature, title: "Validator's signature", meaning: "Claimed validator signature bytes. Raw DA decoding does not verify them." },
  ];
}

// A transaction's publication (a bundle or a batch) as the DA chain carried
// it, read by the node, or a validator-sequenced block no batch carries yet;
// null when the node finds none. An annex holds the bundle after two
// bytes of framing; a witness is the reveal's input-0 witness, whose leaf
// script holds it in pushes (the commit before it carries no data, and is
// not shown).
function Publication({ bundle, mine }) {
  if (bundle === null) return <p className="mt-2.5 text-[12px]">Publication not held by this node</p>;
  const framing = framingParts(bundle);
  const parts = bundleParts(bundle, mine);
  if (bundle.carrier === "witness") {
    return (
      <>
        <p className="mt-2.5 text-[12px]">Commit-reveal: the reveal's witness holds the bundle in its script</p>
        <Parts parts={framing} trailing={`${bundle.bytes} byte script`} />
        <p className="mt-2.5 text-[12px]">The bundle in those pushes</p>
        <Parts parts={parts} />
      </>
    );
  }
  return <Parts parts={[...framing, ...parts]} trailing={`${bundle.bytes} bytes`} />;
}

// Parts of public data as tappable tokens, each detail the wallet's popover,
// anchored at it: it opens at once and moves nothing around it.
function Parts({ parts, trailing }) {
  const [picked, setPicked] = useState(null);
  return (
    <div className="mt-2.5 flex flex-wrap gap-x-1 gap-y-1 font-mono text-[12px]">
      {parts.map((part) => (
        <Popover
          key={part.key}
          label={part.title}
          open={picked === part.key}
          onOpenChange={(next) => setPicked(next ? part.key : null)}
          side="bottom"
          align="center"
          className="w-[250px] p-2.5! font-sans"
          trigger={
            <PressDepth
              depth={0}
              tilt={3}
              aria-label={part.title}
              className={`${GHOST} select-text px-1! font-mono! text-[12px]! ${part.key === picked ? "font-bold!" : "font-normal!"}`}
            >
              {part.hex ? <Short hex={part.hex} head={part.head ?? 6} tail={part.tail ?? 4} inButton /> : part.text}
            </PressDepth>
          }
        >
          <div className="flex flex-col gap-1 text-[12px]">
            <div className="flex min-h-7 items-center justify-between gap-2">
              <span className="text-[13px] font-medium">{part.title}</span>
              {part.hex && <CopyButton value={part.hex} className="h-7! px-2! text-[12px]!" />}
            </div>
            <span>{part.meaning}</span>
          </div>
        </Popover>
      ))}
      {trailing && <span className="self-center pl-1 font-sans text-[11.5px] tabular-nums">{trailing}</span>}
    </div>
  );
}

// The sigils a payload holds: a bundle's groups', a batch's blocks', or a
// block's own.
function payloadSigils(payload) {
  if (!payload) return [];
  if (payload.kind === "batch") return payload.blocks.flatMap((block) => block.sigils);
  if (payload.kind === "block") return payload.sigils;
  return payload.groups.flatMap((group) => group.sigils);
}

// One of this wallet's sigils as its parts: the key it spends, alone until
// it is in a block, then, from the payload that carries it, the anchor it
// was made against, its state commitment and its signature's two halves.
function sigilParts(nullifier, payload) {
  const key = { key: "key", hex: nullifier, title: "Your spent key", meaning: "The one-time key your account spent (the nullifier): it can never be spent again." };
  const sigil = payloadSigils(payload).find((s) => s.nullifier === nullifier);
  if (!sigil) return [key];
  return [
    { key: "anchor", hex: sigil.anchor, title: "Anchor", meaning: "The ledger root your sigil was made against." },
    key,
    { key: "commitment", hex: sigil.commitment, title: "Your state commitment", meaning: "Hides your account's new state." },
    { key: "nonce", hex: sigil.signature.slice(0, 64), title: "Signature nonce (R)", meaning: "The first half of the signature: the x-coordinate of its one-time nonce's public point." },
    { key: "s", hex: sigil.signature.slice(64), title: "Signature (s)", meaning: "The second half, which only the spent key could make for this nonce." },
  ];
}

// One transaction: its id, whether it carries one of this wallet's sigils,
// and, while `open`, its publication, read when first opened so it opens once,
// whole. The space above the publication is its own margin, inside the section
// that opens and closes, so closing ends without a jump. Without a `txid`
// (a validator-sequenced block no batch carries yet) the row is the block
// itself, read at `path`; a validator-sequenced block whose transaction the
// node does not hold the publication of (the memory DA names no transactions)
// falls back to the block too (`fallback`).
function Tx({ txid, path = `/bundle/${txid}`, fallback, nullifiers, mine, open }) {
  const [bundle, setBundle] = useState(undefined);
  useEffect(() => {
    if (!open || bundle !== undefined) return;
    // Not held is null; a failed read stays unread, so opening again retries.
    get(path)
      .then((read) => (read === null && fallback ? get(fallback) : read))
      .then(setBundle, () => {});
  }, [open]);
  return (
    <div className="mt-1.5 flex flex-col">
      <div className="flex items-start justify-between gap-3 text-[12px]">
        {txid ? <TxLink txid={txid} /> : <span />}
        <YoursMark nullifiers={nullifiers} mine={mine} />
      </div>
      <AnimatePresence initial={false}>
        {open && bundle !== undefined && (
          <Collapse key="publication">
            {rawBatchNotice(bundle) && <p className="mt-2 text-[12px]">{rawBatchNotice(bundle)}</p>}
            <Publication bundle={bundle} mine={mine} />
          </Collapse>
        )}
      </AnimatePresence>
    </div>
  );
}

// A row's head that opens its transactions' publications, with interior's
// accordion chevron turning to say so.
function Opener({ open, onToggle, children }) {
  return (
    <PressDepth depth={0} tilt={2} onClick={onToggle} aria-expanded={open} wrapperClassName="w-full" className={`${GHOST} w-full items-start! justify-between! gap-3! text-left font-normal!`}>
      <span className="min-w-0 flex-1">{children}</span>
      <motion.svg width="13" height="13" viewBox="0 0 256 256" fill="none" aria-hidden="true" className="mt-1 shrink-0" initial={false} animate={{ rotate: open ? 180 : 0 }} transition={SPRING}>
        <path d="M208 96l-80 80-80-80" stroke="currentColor" strokeWidth="16" strokeLinecap="round" strokeLinejoin="round" />
      </motion.svg>
    </PressDepth>
  );
}

// The Shielded CSV blocks (those whose transactions carried sigils), newest
// first, numbered among themselves, each with its DA height beside it.
// Tapping a block opens its publications and closes the one open before.
// Under validator sequencing the blocks are the ledger's, each with where it
// stands, and one no batch carries yet opens as the block itself.
function Landed({ blocks, mine, more, onMore, validator }) {
  const [open, setOpen] = useState(null);
  if (!blocks.length) return <Frame><Empty>{validator ? "No blocks yet" : "No sigils have landed yet"}</Empty></Frame>;
  return (
    <Frame>
      <ul className="relative">
        <AnimatePresence initial={false} mode="popLayout">
          {blocks.map((block) => (
            <Row key={blockKey(block)}>
              <Opener open={open === blockKey(block)} onToggle={() => setOpen(open === blockKey(block) ? null : blockKey(block))}>
                <span className="flex items-baseline justify-between gap-2">
                  <span className="text-[15px] font-semibold tabular-nums">Block {formatDigits(block.number)}</span>
                  <span className="text-[12px] font-medium">{sigils(block.state ? block.nullifiers.length : block.txs.reduce((n, tx) => n + tx.nullifiers.length, 0))}</span>
                </span>
                <span className="block text-[11.5px] tabular-nums">
                  <Swap id={`${block.state ?? ""}:${block.height ?? ""}:${block.confirmations ?? ""}`}>
                    {[stateLabel(block), block.height != null && `DA block ${formatDigits(block.height)}`].filter(Boolean).join(" · ")}
                  </Swap>
                </span>
              </Opener>
              {block.txs.map((tx) => (
                <Tx key={tx.txid} txid={tx.txid} fallback={block.state && `/block/${block.number}`} nullifiers={tx.nullifiers} mine={mine} open={open === blockKey(block)} />
              ))}
              {block.state && !block.txs.length && (
                <Tx path={`/block/${block.number}`} nullifiers={block.nullifiers} mine={mine} open={open === blockKey(block)} />
              )}
            </Row>
          ))}
        </AnimatePresence>
      </ul>
      {more && (
        <div className="flex justify-center py-3">
          <PressDepth onClick={onMore}>Older blocks</PressDepth>
        </div>
      )}
    </Frame>
  );
}

function Pending({ pending, mine }) {
  const { queued, in_flight } = pending;
  const [open, setOpen] = useState(false);
  if (!queued.length && !in_flight) {
    return <Frame><Empty>Nothing pending</Empty></Frame>;
  }
  return (
    <Frame>
      <ul className="relative">
        <AnimatePresence initial={false} mode="popLayout">
          {in_flight && (
            <Row key={`mempool-${in_flight.nullifiers.join()}`}>
              {in_flight.txids.length ? (
                <Opener open={open} onToggle={() => setOpen(!open)}>
                  <span className="flex items-baseline justify-between gap-2">
                    <span className="text-[14px] font-medium">In the mempool</span>
                    <span className="text-[12px]">{sigils(in_flight.nullifiers.length)}</span>
                  </span>
                </Opener>
              ) : (
                <div className="flex items-baseline justify-between">
                  <span className="text-[14px] font-medium">Being sent</span>
                  <span className="text-[12px]">{sigils(in_flight.nullifiers.length)}</span>
                </div>
              )}
              <div className="mt-1.5 flex flex-col gap-0.5">
                {in_flight.txids.length ? (
                  in_flight.txids.map((txid, i) => (
                    <Tx key={txid} txid={txid} nullifiers={i === 0 ? in_flight.nullifiers : []} mine={mine} open={open} />
                  ))
                ) : (
                  <YoursMark nullifiers={in_flight.nullifiers} mine={mine} />
                )}
              </div>
            </Row>
          )}
          {queued.length > 0 && (
            <Row key="queued">
              <div className="flex items-baseline justify-between">
                <span className="text-[14px] font-medium">Preconfirmed</span>
                <span className="text-[12px]">{sigils(queued.length)}</span>
              </div>
              <YoursMark nullifiers={queued} mine={mine} />
            </Row>
          )}
        </AnimatePresence>
      </ul>
    </Frame>
  );
}

// Where each of this wallet's sigils stands: in the publisher's queue or
// mempool, or in a block this page loaded, all of which every viewer gets
// alike. Only a sigil in none of them is looked up, once, in the
// publication index, and that lookup does tell the service the nullifier.
function Yours({ mine, blocks, pending, focus }) {
  const [found, setFound] = useState({});
  // The row open (the one the wallet linked to, at first), and the payloads
  // read for them, by the path read.
  const [open, setOpen] = useState(focus || null);
  const [bundles, setBundles] = useState({});
  const asked = useRef(new Set());
  const queued = new Set(pending.queued);
  const flying = new Set(pending.in_flight?.nullifiers ?? []);
  const list = [...mine];
  const loaded = useMemo(() => {
    const at = {};
    for (const block of blocks) {
      // A validator-sequenced block's sigils are in it before any
      // transaction carries them.
      for (const n of block.nullifiers ?? []) at[n] = { height: block.height, number: block.number, label: stateLabel(block) };
      for (const tx of block.txs) for (const n of tx.nullifiers) at[n] = { ...at[n], height: block.height, number: block.number, txid: tx.txid };
    }
    return at;
  }, [blocks]);
  const where = (n) => loaded[n] ?? found[n];
  // Each is asked once, so its answer is kept whenever it comes.
  useEffect(() => {
    (async () => {
      for (const n of list) {
        if (where(n) || queued.has(n) || flying.has(n) || asked.current.has(n)) continue;
        asked.current.add(n);
        const location = await get(`/publication/${n}`).catch(() => null);
        if (location) setFound((all) => ({ ...all, [n]: publicationPosition(location) }));
      }
    })();
  }, [list.join(), loaded, pending]);
  const state = (n) =>
    where(n)
      ? [where(n).number ? `Block ${formatDigits(where(n).number)}` : `DA block ${formatDigits(where(n).height)}`, where(n).label].filter(Boolean).join(" · ")
      : flying.has(n)
        ? "In the mempool"
        : queued.has(n)
          ? "Preconfirmed"
          : "Not landed yet";
  // Where a sigil's payload is read: the annex of the transaction carrying
  // it, or the validator's block while no transaction does.
  const pathOf = (n) => (where(n)?.txid ? `/bundle/${where(n).txid}` : where(n)?.label ? `/block/${where(n).number}` : undefined);
  const path = open ? pathOf(open) : undefined;
  useEffect(() => {
    if (!path || path in bundles) return;
    get(path).then((read) => setBundles((all) => ({ ...all, [path]: read })), () => {});
  }, [path]);
  // Landed, it opens once its publication is read; on its way, at once with its
  // key, and stays open as it lands, its parts filling in.
  const shownBare = useRef(new Set());
  const ready = (n) => {
    if (!where(n)) shownBare.current.add(n);
    return shownBare.current.has(n) || pathOf(n) in bundles;
  };
  if (!list.length) {
    return (
      <Frame>
        <Empty>No sigils from this wallet yet</Empty>
      </Frame>
    );
  }
  return (
    <Frame>
      <ul className="relative">
        <AnimatePresence initial={false} mode="popLayout">
          {list.map((n) => (
            <Row key={n}>
              <Opener open={open === n} onToggle={() => setOpen(open === n ? null : n)}>
                <span className={`flex items-baseline justify-between gap-2 ${n === focus ? "font-semibold" : ""}`}>
                  <span className="text-[12.5px]">
                    <Short hex={n} inButton />
                  </span>
                  <span className="text-[13px] font-medium">
                    <Swap id={state(n)}>{state(n)}</Swap>
                  </span>
                </span>
              </Opener>
              {where(n)?.txid && (
                <div className="mt-1 text-[12px]">
                  <TxLink txid={where(n).txid} />
                </div>
              )}
              <AnimatePresence initial={false}>
                {open === n && ready(n) && (
                  <Collapse key="sigil">
                    <Parts parts={sigilParts(n, bundles[pathOf(n)])} />
                  </Collapse>
                )}
              </AnimatePresence>
            </Row>
          ))}
        </AnimatePresence>
      </ul>
    </Frame>
  );
}

function Explorer() {
  const { status, blocks, pending, error, more, loadMore } = useExplorer();
  const mine = useMemo(() => new Set(ownNullifiers()), [blocks, pending]);
  // A wallet links here as /explorer#<nullifier>: open on its sigil.
  const focus = useMemo(() => {
    try {
      return decodeURIComponent(location.hash.slice(1));
    } catch {
      return "";
    }
  }, []);
  const [{ tab, dir }, setView] = useState({ tab: focus ? "yours" : "landed", dir: 1 });
  const shift = useReducedMotion() ? 0 : dir;
  const validator = status?.sequencing === "validator";
  const TABS = tabs(validator);
  const select = (next) => {
    const order = (value) => TABS.findIndex((t) => t.value === value);
    setView((prev) => ({ tab: next, dir: order(next) < order(prev.tab) ? -1 : 1 }));
  };
  const waiting = pending.queued.length + (pending.in_flight?.nullifiers.length ?? 0);

  return (
    <main className="mx-auto flex h-dvh max-w-[480px] flex-col justify-center px-4 pb-[max(12px,env(safe-area-inset-bottom))] pt-[max(12px,env(safe-area-inset-top))]">
      <div className="flex h-full max-h-[620px] min-h-0 flex-col">
        <section className="flex h-[92px] shrink-0 flex-col items-center justify-center gap-1 pb-4">
          {/* The Shielded CSV blocks, then every DA block scanned (heights count
              from 0). "Blocks" stands where ValueFlash's arrow would, so the
              number and the word are centred together. */}
          <motion.div initial={false} animate={{ opacity: status ? 1 : 0 }} transition={IN} className="flex items-baseline text-[34px] leading-none">
            <ValueFlash
              value={status?.shielded_blocks ?? 0}
              format={formatDigits}
              label="Shielded CSV blocks"
              trailing={<span className="text-[15px] font-medium">{status?.shielded_blocks === 1 ? "Block" : "Blocks"}</span>}
              trailingClassName="self-end pb-[0.12em]"
              className="px-0! py-0! text-[1em]! leading-none! font-semibold! tracking-tight"
            />
          </motion.div>
          <div className="h-5 text-[13px] tabular-nums">
            <Swap id={error || "ok"}>
              {error || [status?.scanned_height != null && `${formatDigits(status.scanned_height + 1)} DA ${status.scanned_height === 0 ? "block" : "blocks"}`, waiting && `${waiting} pending`].filter(Boolean).join(" · ")}
            </Swap>
          </div>
        </section>
        <div className="py-3">
          <SegmentedControl label="Explorer" options={TABS} value={tab} onValueChange={select} className="w-full" />
        </div>
        <div className="relative flex min-h-0 flex-1 flex-col overflow-hidden">
          <AnimatePresence initial={false} mode="popLayout" custom={shift}>
            <Pane key={tab} dir={shift}>
              {tab === "landed" && (
                <Landed blocks={blocks} mine={mine} more={more && blocks.length > 0} onMore={loadMore} validator={validator} />
              )}
              {tab === "pending" && <Pending pending={pending} mine={mine} />}
              {tab === "yours" && <Yours mine={mine} blocks={blocks} pending={pending} focus={focus} />}
            </Pane>
          </AnimatePresence>
        </div>
        <div className="mt-3 flex justify-center">
          <PressDepth depth={0} onClick={() => location.assign("/")} className={TEXT_ACTION}>
            <svg viewBox="0 -960 960 960" fill="currentColor" aria-hidden="true" className="size-[14px]">
              <path d={WALLET_ICON} />
            </svg>
            To Wallet
          </PressDepth>
        </div>
      </div>
    </main>
  );
}

createRoot(document.getElementById("root")).render(
  <MotionConfig reducedMotion="user">
    <TooltipGroup>
      <Explorer />
    </TooltipGroup>
  </MotionConfig>,
);
