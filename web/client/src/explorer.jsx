// The block explorer: the sigils this network's publisher put on the DA
// layer, and nothing that is not already public there. A sigil is an
// ephemeral key (shown as its nullifier), a hiding commitment, an anchor and
// a signature: no amount, address, payer or payee, so none is shown. Landed
// lists the DA blocks whose transactions carried sigils (each transaction a
// link to the DA chain's own explorer, Mutinynet's); Pending, what the
// publisher accepted that no block holds yet, in the mempool or still queued
// with its receipt. A key in this browser's wallet history is marked Yours:
// the marker matches cached sent-payment nullifiers on this device. The
// accompanying payload bytes remain unverified server claims.
//
// Under validator sequencing (`status.sequencing`) the blocks are the
// ledger's own, which exist before any DA block carries them: Blocks lists
// them by ordinal, each Sequenced (signed, in no batch yet), Posted (its
// batch is in the mempool) or L1-confirmed (its batch landed, with how many
// DA blocks since), and opening one lays out the batch that carries it, or
// the block alone until one does.

import { createBlockRefresh, refreshExplorer, createPublicationLookup, pendingSummary, pendingBundleKey, pendingKeys, pendingState, standsOpen, readPublications, walletPublication, publicationNotice, bundleParts, sigilParts } from "./explorer-data.js";
import { witnessMatches } from "./explorer-witness.js";
import { RESTARTING, isRestarting, restarted, restartingError } from "./maintenance.js";
import { Fragment, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { createRoot } from "react-dom/client";
import { AnimatePresence, MotionConfig, motion } from "motion/react";
import { CopyButton, useCopyToClipboard } from "./components/interior/copy-button";
import { Popover } from "./components/interior/popover";
import { PressDepth } from "./components/interior/press-depth";
import { Tooltip, TooltipGroup } from "./components/interior/tooltip-group";
import { SegmentedControl } from "./components/interior/segmented-control";
import { ValueFlash } from "./components/interior/value-flash";
import { Collapse, FADE, IN, Pane, SPRING, Swap } from "./motion.jsx";
import { TEXT_ACTION, formatDigits } from "./shell.jsx";
import { watchSystemTheme } from "./theme.js";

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

// Every request ends after REQUEST_MS: one that never answered would hold the
// poll guard, and with it every later poll, for good. It is under POLL_MS, so
// a poll held up by one hung request is over before the next is due.
const REQUEST_MS = 8000;

// One signal that ends when either does. `AbortSignal.any` is missing from
// older browsers this page still opens in (Safari before 17.4), where one
// controller follows both instead.
function either(a, b) {
  if (typeof AbortSignal.any === "function") return AbortSignal.any([a, b]);
  const both = new AbortController();
  for (const signal of [a, b]) {
    if (signal.aborted) both.abort(signal.reason);
    else signal.addEventListener("abort", () => both.abort(signal.reason), { once: true });
  }
  return both.signal;
}

async function get(path, signal) {
  const timeout = AbortSignal.timeout(REQUEST_MS);
  const res = await fetch(`${API}${path}`, { signal: signal ? either(signal, timeout) : timeout });
  if (res.status === 404) return null;
  if (isRestarting(res)) throw restartingError();
  if (!res.ok) throw new Error(`${res.status} ${res.statusText}`);
  return res.json();
}

// What a failed read shows; the explorer polls again on its own.
const explorerFailure = (e) => (restarted(e) ? RESTARTING : `The explorer service did not answer (${e.message})`);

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
  const refreshBlocks = useRef(null);
  if (!refreshBlocks.current) refreshBlocks.current = createBlockRefresh(get, PAGE);
  // The poll and the Older blocks read in flight, each as the AbortController
  // that can end it, or null: the guards that keep one of each at a time.
  const polling = useRef(null);
  const loading = useRef(null);
  const queuedMore = useRef(false);
  const [status, setStatus] = useState(null);
  const [blocks, setBlocks] = useState([]);
  // Until `/blocks` first answers, whether any block has landed is not known.
  const [blocksRead, setBlocksRead] = useState(false);
  // Until `/pending` first answers, what is pending is not known.
  const [pending, setPending] = useState({ queued: [], in_flight: null, unread: true });
  const [more, setMore] = useState(true);
  const [catchingUp, setCatchingUp] = useState(false);
  const [error, setError] = useState("");

  // A failed or timed-out read changes nothing shown but the error line. A
  // poll abandoned for a newer one (see `pageshow` below) no longer sets
  // status, pending or the error; a block refresh it completed is still
  // applied, since its cursors have already moved (see `refreshExplorer`).
  const poll = useCallback(async () => {
    if (polling.current || loading.current) return;
    const run = new AbortController();
    polling.current = run;
    const { signal } = run;
    try {
      await refreshExplorer({
        get, signal, refreshBlocks: refreshBlocks.current, loaded: loadedRef.current,
        onStatus: (s) => signal.aborted || setStatus(unlessSame(s)),
        onBlocks: ({ blocks: b, catchingUp }) => {
          setCatchingUp(catchingUp);
          const firstPage = loadedRef.current.length === 0;
          setMore((current) => (firstPage || current) && b.length > 0 && b.at(-1).number > 1);
          loadedRef.current = b;
          setBlocks(unlessSame(b));
          setBlocksRead(true);
        },
        // Without a publisher here, nothing is pending.
        onPending: (p) => signal.aborted || setPending(unlessSame(p ?? { queued: [], in_flight: null })),
      });
      if (!signal.aborted) setError("");
    } catch (e) {
      if (!signal.aborted) setError(explorerFailure(e));
    } finally {
      if (polling.current === run) {
        polling.current = null;
        if (queuedMore.current) { queuedMore.current = false; loadMore(); }
      }
    }
  }, []);

  // A page restored from the back/forward cache may hold a request from
  // before it was cached that will never answer: it is abandoned and a fresh
  // poll starts at once.
  useEffect(() => {
    poll();
    const timer = setInterval(poll, POLL_MS);
    const restored = (event) => {
      if (!event.persisted) return;
      polling.current?.abort();
      polling.current = null;
      loading.current?.abort();
      loading.current = null;
      poll();
    };
    window.addEventListener("pageshow", restored);
    return () => {
      clearInterval(timer);
      window.removeEventListener("pageshow", restored);
    };
  }, [poll]);

  // One page at a time.
  const loadMore = async () => {
    if (polling.current) { queuedMore.current = true; return; }
    if (loading.current) return;
    const run = new AbortController();
    loading.current = run;
    try {
      const before = loadedRef.current.at(-1)?.number;
      const page = await get(`/blocks?limit=${PAGE}${before ? `&before=${before}` : ""}`, run.signal);
      const loaded = loadedRef.current;
      const merged = [...loaded, ...page.filter((b) => !loaded.some((l) => blockKey(l) === blockKey(b)))];
      // Publish the new floor before releasing the guard; React may defer
      // its state update until after the next poll or Older blocks press.
      loadedRef.current = merged;
      setBlocks(unlessSame(merged));
      setBlocksRead(true);
      setMore(page.length > 0 && page.at(-1).number > 1);
    } catch (e) {
      if (!run.signal.aborted) setError(explorerFailure(e));
    } finally {
      if (loading.current === run) loading.current = null;
    }
  };

  return { status, blocks, blocksRead, pending, error, more, loadMore, catchingUp };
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

// Only a key match: the server's other sigil bytes remain unverified.
function YoursMark({ nullifiers, mine }) {
  const count = nullifiers.filter((n) => mine.has(n)).length;
  if (!count) return null;
  return <span className="text-[12px] font-semibold">{count === 1 ? "Wallet nullifier match" : `${count} wallet nullifier matches`}</span>;
}

// A framed list that scrolls inside, like the wallet's history.
function Frame({ children }) {
  return <div className="no-scrollbar min-h-0 flex-1 overflow-y-auto rounded-[12px] border border-black dark:border-white">{children}</div>;
}

function Empty({ children }) {
  return <p className="px-6 py-10 text-center text-[13px]">{children}</p>;
}

function Row({ id, children }) {
  return (
    <motion.li id={id} layout="position" {...FADE} transition={SPRING} className="border-b border-black px-3.5 py-3 dark:border-white">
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

// Each excerpt comes from the node's raw witness element. A script push
// header can interrupt a sigil, so leave it unmarked but keep it in the
// copied string: Find on the Bitcoin explorer sees the header too.
function RawWitness({ bundle, mine, focus }) {
  const matches = useMemo(() => witnessMatches(bundle, focus ? new Set([focus]) : mine), [bundle, mine, focus]);
  if (!matches.length) return null;
  const hex = bundle.witness_hex;
  const slice = (start, end) => hex.slice(start * 2, end * 2);
  return (
    <section aria-label="Raw witness" className="mt-3 rounded-[9px] border border-current p-3 text-[12px]">
      <h3 className="font-semibold">Raw witness</h3>
      <p>Input 0 · Witness item {bundle.witness_index + 1} · {bundle.carrier === "annex" ? "Taproot annex" : "Taproot script"}</p>
      {matches.map(({ nullifier, spans }) => {
        const start = spans[0].start;
        const end = spans.at(-1).end;
        return (
          <div key={start} className="mt-2 border-t border-current pt-2">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <span>Bytes {formatDigits(start)}–{formatDigits(end - 1)}{!focus && <> · <Short hex={nullifier} /></>}</span>
              <CopyButton label="Copy witness hex" value={slice(start, end)} className="h-7! px-2! text-[12px]!" />
            </div>
            <code className="mt-2 block select-text break-all text-[12px] leading-relaxed" dir="ltr">
              {slice(Math.max(0, start - 8), start)}
              {spans.map((span, i) => (
                <Fragment key={span.start}>
                  {i > 0 && slice(spans[i - 1].end, span.start)}
                  <mark className="bg-black text-white dark:bg-white dark:text-black">{slice(span.start, span.end)}</mark>
                </Fragment>
              ))}
              {slice(end, end + 8)}
            </code>
          </div>
        );
      })}
      <p className="mt-2">The highlight marks the sigil bytes. Use Find on page to locate the copied hex in the transaction’s Witness field.</p>
      {matches.some(({ spans }) => spans.length > 1) && <p>Unhighlighted bytes between sigil fragments are script push headers. The copy includes them.</p>}
    </section>
  );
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
  const parts = bundleParts(bundle, mine, formatDigits);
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

// One transaction: its id, whether it carries one of this wallet's sigils,
// and, while `open`, its publication, read when first opened so it opens once,
// whole. The space above the publication is its own margin, inside the section
// that opens and closes, so closing ends without a jump. Without a `txid`
// (a validator-sequenced block no batch carries yet) the row is the block
// itself, read at `path`; a validator-sequenced block whose transaction the
// node does not hold the publication of (the memory DA names no transactions)
// falls back to the block too (`fallback`).
function Tx({ txid, path = `/bundle/${txid}`, fallback, nullifiers, mine, open, marked }) {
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
        <span className="flex flex-col items-end">
          {marked && <span className="text-[12px] font-semibold">Sender's sigil</span>}
          <YoursMark nullifiers={nullifiers} mine={mine} />
        </span>
      </div>
      <AnimatePresence initial={false}>
        {open && bundle !== undefined && (
          <Collapse key="publication">
            {publicationNotice(bundle) && <p className="mt-2 text-[12px]">{publicationNotice(bundle)}</p>}
            <RawWitness bundle={bundle} mine={mine} />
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
function Landed({ blocks, read, mine, more, onMore, validator, catchingUp, target, missing }) {
  const [open, setOpen] = useState(null);
  const found = target && blocks.find((block) => block.root === target.root);
  const foundKey = found && blockKey(found);
  useEffect(() => {
    if (!foundKey) return;
    setOpen(foundKey);
    document.getElementById(`block-${target.root}`)?.scrollIntoView({ block: "center" });
  }, [foundKey]);
  // Empty is said only once `/blocks` has answered.
  if (!blocks.length) return <Frame><Empty>{!read ? "Loading…" : validator ? "No blocks yet" : "No sigils have landed yet"}</Empty></Frame>;
  return (
    <Frame>
      {catchingUp && <p className="py-2 text-[12px]" role="status">Loading newer blocks…</p>}
      {missing && <p className="px-3.5 py-3 text-[12px]" role="status">The sender's sigil's block is not among the blocks the explorer lists</p>}
      <ul className="relative">
        <AnimatePresence initial={false} mode="popLayout">
          {blocks.map((block) => (
            <Row key={blockKey(block)} id={block === found ? `block-${block.root}` : undefined}>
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
                {block === found && <span className="block text-[12px] font-semibold">Carries the sender's sigil</span>}
              </Opener>
              {block.txs.map((tx) => (
                <Tx key={tx.txid} txid={tx.txid} fallback={block.state && `/block/${block.number}`} nullifiers={tx.nullifiers} mine={mine} open={open === blockKey(block)} marked={block === found && tx.txid === target.txid} />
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
  const { queued } = pending;
  const { bundles } = pendingSummary(pending);
  const [open, setOpen] = useState(null);
  if (!queued.length && !bundles.length) {
    return <Frame><Empty>{pending.unread ? "Loading…" : "Nothing pending"}</Empty></Frame>;
  }
  return (
    <Frame>
      <ul className="relative">
        <AnimatePresence initial={false} mode="popLayout">
          {bundles.map((bundle) => (
            <Row key={`mempool-${pendingBundleKey(bundle)}`}>
              {bundle.txids.length ? (
                <Opener open={open === pendingBundleKey(bundle)} onToggle={() => setOpen(open === pendingBundleKey(bundle) ? null : pendingBundleKey(bundle))}>
                  <span className="flex items-baseline justify-between gap-2">
                    <span className="text-[14px] font-medium">In the mempool</span>
                    <span className="text-[12px]">{sigils(bundle.nullifiers.length)}</span>
                  </span>
                </Opener>
              ) : (
                <div className="flex items-baseline justify-between">
                  <span className="text-[14px] font-medium">Being sent</span>
                  <span className="text-[12px]">{sigils(bundle.nullifiers.length)}</span>
                </div>
              )}
              <div className="mt-1.5 flex flex-col gap-0.5">
                {bundle.txids.length ? (
                  bundle.txids.map((txid, i) => (
                    <Tx key={txid} txid={txid} nullifiers={i === 0 ? bundle.nullifiers : []} mine={mine} open={open === pendingBundleKey(bundle)} />
                  ))
                ) : (
                  <YoursMark nullifiers={bundle.nullifiers} mine={mine} />
                )}
              </div>
            </Row>
          ))}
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
function Yours({ mine, blocks, pending, focus, sequencing }) {
  const [, setLookupRevision] = useState(0);
  const lookup = useRef(null);
  if (!lookup.current) lookup.current = createPublicationLookup(get);
  // The row open (the one the wallet linked to, at first), and the payloads
  // read for them, by the path read.
  const [open, setOpen] = useState(focus || null);
  // The row the reader opened by hand, as against the one a link opened.
  const [chosen, setChosen] = useState(null);
  const [bundles, setBundles] = useState({});
  const { partial } = pendingSummary(pending);
  // What is shown as pending is what can still land. Every key the lists
  // name, expired ones too, is kept from the lookups below.
  const keys = pendingKeys(pending);
  const { listed } = keys;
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
  const where = (n) => walletPublication(keys, n, loaded, lookup.current, sequencing);
  // Each is asked once, so its answer is kept whenever it comes. Asking
  // names the nullifier to the server, which is not done for one the
  // publisher may still hold: while `/pending` leaves some out, a key absent
  // from its lists may be among them, so nothing is asked until it lists all,
  // nor before it has answered at all. A newer pending list replaces this
  // effect, which stops the requests the older list would still have sent.
  // It is a layout effect so that this happens as the newer list is shown: a
  // passive effect is cleaned up later, and an answer arriving in between
  // would let the older run send its next nullifier.
  useLayoutEffect(() => {
    if (partial) return;
    let stopped = false;
    const missing = list.filter((n) => !where(n) && !listed.has(n));
    readPublications(lookup.current, missing, () => stopped, () => setLookupRevision((revision) => revision + 1));
    return () => {
      stopped = true;
    };
  }, [list.join(), loaded, pending, sequencing]);
  const state = (n) =>
    where(n)
      ? [where(n).number ? `Block ${formatDigits(where(n).number)}` : `DA block ${formatDigits(where(n).height)}`, where(n).label].filter(Boolean).join(" · ")
      : pendingState(keys, n, partial);
  // Where a sigil's payload is read: the annex of the transaction carrying
  // it, or the validator's block while no transaction does.
  const pathOf = (n) => (where(n)?.txid ? `/bundle/${where(n).txid}` : where(n)?.label ? `/block/${where(n).number}` : undefined);
  // A location only `/pending` gave is shown, and its publication read once
  // the reader opens the row: see `standsOpen`.
  const shown = (n) => standsOpen(n, open, chosen, listed.has(n) && Boolean(where(n)));
  const toggle = (n) => {
    setChosen(shown(n) ? null : n);
    setOpen(shown(n) ? null : n);
  };
  const path = open && shown(open) ? pathOf(open) : undefined;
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
              <Opener open={shown(n)} onToggle={() => toggle(n)}>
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
                {shown(n) && ready(n) && (
                  <Collapse key="sigil">
                    {publicationNotice(bundles[pathOf(n)]) && <p className="mt-2 text-[12px]">{publicationNotice(bundles[pathOf(n)])}</p>}
                    <RawWitness bundle={bundles[pathOf(n)]} focus={n} />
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

function returnToWallet() {
  location.assign("/");
}

function useWalletBackSwipe() {
  useEffect(() => {
    let start = null;
    const cancel = () => { start = null; };
    const begin = ({ touches }) => {
      const touch = touches[0];
      start = touches.length === 1 && touch.clientX <= 24 ? touch : null;
    };
    const move = ({ touches }) => {
      if (!start) return;
      const touch = touches[0];
      if (touches.length !== 1 || touch.identifier !== start.identifier) return cancel();
      const across = touch.clientX - start.clientX;
      const down = Math.abs(touch.clientY - start.clientY);
      if (down > 20 && down >= Math.abs(across)) cancel();
    };
    const end = ({ changedTouches, touches }) => {
      const origin = start;
      cancel();
      if (!origin || touches.length || changedTouches.length !== 1) return;
      const touch = changedTouches[0];
      const across = touch.clientX - origin.clientX;
      if (touch.identifier === origin.identifier && across >= 72 && across > 1.5 * Math.abs(touch.clientY - origin.clientY)) {
        returnToWallet();
      }
    };

    const listeners = { touchstart: begin, touchmove: move, touchend: end, touchcancel: cancel };
    for (const [type, listener] of Object.entries(listeners)) document.addEventListener(type, listener, { passive: true });
    return () => {
      for (const [type, listener] of Object.entries(listeners)) document.removeEventListener(type, listener);
    };
  }, []);
}

function Explorer() {
  useWalletBackSwipe();
  const { status, blocks, blocksRead, pending, error, more, loadMore, catchingUp } = useExplorer();
  const mine = useMemo(() => new Set(ownNullifiers()), [blocks, pending]);
  // A wallet links here as /explorer#<nullifier>: open on its sigil. A
  // received payment links as #block=<root> (the ledger root of the block that
  // carries the sender's sigil) with &tx=<txid> once known: open on that block.
  const hash = useMemo(() => {
    try {
      return decodeURIComponent(location.hash.slice(1));
    } catch {
      return "";
    }
  }, []);
  const target = useMemo(() => {
    if (!hash.startsWith("block=")) return null;
    const params = new URLSearchParams(hash);
    return { root: params.get("block"), txid: params.get("tx") };
  }, [hash]);
  const focus = target ? "" : hash;
  const [tab, select] = useState(focus ? "yours" : "landed");
  // Older pages are loaded, up to a limit, until the target block is among them.
  const found = target && blocks.some((block) => block.root === target.root);
  const searching = target && !found && more && blocks.length > 0 && blocks.length < 10 * PAGE;
  useEffect(() => {
    if (searching) loadMore();
  }, [searching, blocks]);
  const validator = status?.sequencing === "validator";
  const TABS = tabs(validator);
  const { count: waiting, atLeast } = pendingSummary(pending);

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
              {error || [status?.scanned_height != null && `${formatDigits(status.scanned_height + 1)} DA ${status.scanned_height === 0 ? "block" : "blocks"}`, waiting && `${waiting}${atLeast ? "+" : ""} pending`].filter(Boolean).join(" · ")}
            </Swap>
          </div>
        </section>
        <div className="py-3">
          <SegmentedControl label="Explorer" options={TABS} value={tab} onValueChange={select} className="w-full" />
        </div>
        <div className="relative flex min-h-0 flex-1 flex-col overflow-hidden">
          <AnimatePresence initial={false} mode="wait">
            <Pane key={tab}>
              {tab === "landed" && (
                <Landed catchingUp={catchingUp} blocks={blocks} read={blocksRead} mine={mine} more={more && blocks.length > 0} onMore={loadMore} validator={validator} target={target} missing={target && blocks.length > 0 && !found && !searching} />
              )}
              {tab === "pending" && <Pending pending={pending} mine={mine} />}
              {tab === "yours" && <Yours mine={mine} blocks={blocks} pending={pending} focus={focus} sequencing={status?.sequencing} />}
            </Pane>
          </AnimatePresence>
        </div>
        <div className="mt-3 flex justify-center">
          <PressDepth depth={0} onClick={returnToWallet} className={TEXT_ACTION}>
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

watchSystemTheme();
createRoot(document.getElementById("root")).render(
  <MotionConfig reducedMotion="user">
    <TooltipGroup>
      <Explorer />
    </TooltipGroup>
  </MotionConfig>,
);
