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

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { createRoot } from "react-dom/client";
import { AnimatePresence, MotionConfig, motion, useReducedMotion } from "motion/react";
import { PressDepth } from "./components/interior/press-depth";
import { SegmentedControl } from "./components/interior/segmented-control";
import { ValueFlash } from "./components/interior/value-flash";
import { Collapse, FADE, IN, Pane, SPRING, Swap } from "./motion.jsx";
import { TEXT_ACTION, formatDigits } from "./shell.jsx";

// A PressDepth that reads as text: no border, no depth.
const GHOST = "h-auto! border-0! px-0! py-0.5!";

const network = JSON.parse(document.getElementById("network").textContent);
const API = network.explorer_api;
// Where a transaction id links: the DA chain's explorer.
const DA_EXPLORER = network.explorer ?? (network.chain === "test" ? "https://mutinynet.com" : null);
const POLL_MS = 10000;
const PAGE = 20;
const TABS = [
  { value: "landed", label: "Landed" },
  { value: "pending", label: "Pending" },
  { value: "yours", label: "Yours" },
];

async function get(path) {
  const res = await fetch(`${API}${path}`);
  if (res.status === 404) return null;
  if (!res.ok) throw new Error(`${res.status} ${res.statusText}`);
  return res.json();
}

function sigils(n) {
  return `${n} ${n === 1 ? "sigil" : "sigils"}`;
}

function short(hex) {
  return `${hex.slice(0, 8)}…${hex.slice(-6)}`;
}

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

function useExplorer() {
  const [status, setStatus] = useState(null);
  const [blocks, setBlocks] = useState([]);
  const [pending, setPending] = useState({ queued: [], in_flight: null });
  const [more, setMore] = useState(true);
  const [error, setError] = useState("");

  const poll = useCallback(async () => {
    try {
      const [s, b, p] = await Promise.all([get("/status"), get(`/blocks?limit=${PAGE}`), get("/pending")]);
      setStatus(s);
      // Without a publisher here, nothing is pending.
      setPending(p ?? { queued: [], in_flight: null });
      // New blocks come in on top; pages already loaded below stay.
      setBlocks((loaded) => {
        const newest = b.length ? b[b.length - 1].height : Infinity;
        return [...b, ...loaded.filter((block) => block.height < newest)];
      });
      setError("");
    } catch (e) {
      setError(`The explorer service did not answer (${e.message})`);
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
    if (loading.current) return;
    loading.current = true;
    try {
      const before = blocks[blocks.length - 1]?.height;
      const page = await get(`/blocks?limit=${PAGE}${before ? `&before=${before}` : ""}`);
      setBlocks((loaded) => [...loaded, ...page.filter((b) => !loaded.some((l) => l.height === b.height))]);
      if (page.length < PAGE) setMore(false);
    } catch (e) {
      setError(`The explorer service did not answer (${e.message})`);
    } finally {
      loading.current = false;
    }
  };

  return { status, blocks, pending, error, more, loadMore };
}

// The whole transaction id, which wraps: it is what a reader compares.
function TxLink({ txid }) {
  const text = <span className="break-all font-mono">{txid}</span>;
  return DA_EXPLORER ? (
    <PressDepth
      depth={0}
      tilt={2}
      onClick={() => window.open(`${DA_EXPLORER}/tx/${txid}`, "_blank", "noreferrer")}
      aria-label={`Transaction ${txid}`}
      wrapperClassName="max-w-full"
      className={`${GHOST} justify-start! text-left text-[12px]! font-medium!`}
    >
      {text}
    </PressDepth>
  ) : (
    text
  );
}

function Sigil({ nullifier, yours }) {
  return (
    <div className="flex items-center justify-between gap-2 font-mono text-[12.5px]">
      <span title={nullifier}>{short(nullifier)}</span>
      {yours && <span className="font-sans text-[12px] font-semibold">Yours</span>}
    </div>
  );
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

function bytes(hex) {
  return `${hex.slice(0, 6)}…${hex.slice(-4)}`;
}

// The annex as its parts, in order: each a token to tap, with what it holds
// and means. Other accounts' sigils fold into one "…" per run; this
// browser's own are shown field by field.
function annexParts(bundle, mine) {
  const parts = [
    { key: "prefix", text: bundle.annex.prefix, title: "Annex prefix", value: `0x${bundle.annex.prefix}`, meaning: "Marks the last witness item of the first input as a Taproot annex (BIP 341). Bitcoin nodes relay it but do not interpret it." },
    { key: "tag", text: bundle.annex.tag, title: "Data tag", value: `0x${bundle.annex.tag}`, meaning: "Application data: no Bitcoin consensus rule reads what follows." },
    { key: "publisher", text: bytes(bundle.publisher), title: "Publisher key", value: bundle.publisher, meaning: "The permissioned publisher that signed this bundle. Nodes accept bundles only from the publisher key they pin." },
    { key: "signature", text: bytes(bundle.signature), title: "Bundle signature", value: bundle.signature, meaning: "The publisher's BIP340 signature over every sigil in the bundle, so none can be added, dropped or changed." },
  ];
  bundle.groups.forEach((group, g) => {
    parts.push({ key: `anchor-${g}`, text: bytes(group.anchor), title: "Anchor", value: group.anchor, meaning: `The ledger root the ${sigils(group.count)} after it were made against, written once for the group. Each is to prove its key unspent up to this root; in this demo the proofs are stubs.` });
    parts.push({ key: `count-${g}`, text: group.count.toString(16).padStart(2, "0"), title: "Sigils with this anchor", value: String(group.count), meaning: "One byte: how many sigils follow under this anchor." });
    let hidden = 0;
    const fold = (i) => {
      if (!hidden) return;
      parts.push({ key: `others-${g}-${i}`, text: "…", title: hidden === 1 ? "Another account's sigil" : `${hidden} other accounts' sigils`, value: `${hidden * 128} bytes`, meaning: "Left out here. Each is a nullifier, a commitment and a signature: public, but nothing in them says whose they are." });
      hidden = 0;
    };
    group.sigils.forEach((sigil, i) => {
      if (!mine.has(sigil.nullifier)) return void (hidden += 1);
      fold(i);
      parts.push(
        { key: `n-${sigil.nullifier}`, text: bytes(sigil.nullifier), yours: true, title: "Your sigil's nullifier", value: sigil.nullifier, meaning: "The one-time key your account spent in this finalisation. It is revealed once, and the ledger refuses it ever after: that is what stops a double spend." },
        { key: `c-${sigil.nullifier}`, text: bytes(sigil.commitment), yours: true, title: "Your state commitment", value: sigil.commitment, meaning: "A hiding commitment to your account's new state. Your balance, coins and payees stay behind it." },
        { key: `s-${sigil.nullifier}`, text: bytes(sigil.signature), yours: true, title: "Your sigil's signature", value: sigil.signature, meaning: "Your account's signature, with the spent key, over the commitment and the anchor." },
      );
    });
    fold(group.sigils.length);
  });
  return parts;
}

// A transaction's Taproot annex, read from the node that published it.
function Annex({ txid, mine }) {
  const [bundle, setBundle] = useState(undefined);
  const [picked, setPicked] = useState(null);
  useEffect(() => {
    get(`/bundle/${txid}`).then(setBundle, () => setBundle(null));
  }, [txid]);
  if (bundle === undefined) return <p className="text-[12px]">Reading the annex…</p>;
  if (bundle === null) return <p className="text-[12px]">Annex not held by this node</p>;
  const parts = annexParts(bundle, mine);
  const detail = parts.find((p) => p.key === picked);
  return (
    <div className="mt-1.5 flex flex-col gap-2">
      <div className="text-[12px]">Taproot annex · {bundle.bytes} bytes</div>
      <div className="flex flex-wrap gap-x-1 gap-y-1 font-mono text-[12px]">
        {parts.map((part) => (
          <PressDepth
            key={part.key}
            depth={0}
            tilt={3}
            onClick={() => setPicked(part.key === picked ? null : part.key)}
            aria-label={part.title}
            className={`${GHOST} px-1! font-mono! text-[12px]! ${part.yours ? "bg-black! text-white! dark:bg-white! dark:text-black!" : ""} ${
              part.key === picked ? "font-bold!" : "font-normal!"
            }`}
          >
            {part.text}
          </PressDepth>
        ))}
      </div>
      <AnimatePresence initial={false}>
        {detail && (
          <Collapse key="detail">
            <div className="rounded-[9px] border border-black p-2.5 text-[12px] dark:border-white">
              <Swap id={detail.key} className="flex-col">
                <span className="flex flex-col gap-1">
                  <span className="text-[13px] font-medium">{detail.title}</span>
                  <span className="break-all font-mono">{detail.value}</span>
                  <span>{detail.meaning}</span>
                </span>
              </Swap>
            </div>
          </Collapse>
        )}
      </AnimatePresence>
    </div>
  );
}

// One transaction: its id, its sigils, and its annex on demand.
function Tx({ txid, nullifiers, mine }) {
  const [open, setOpen] = useState(false);
  return (
    <div className="mt-1.5 flex flex-col gap-1">
      <div className="text-[12px]">
        <TxLink txid={txid} />
      </div>
      {nullifiers.map((n) => (
        <Sigil key={n} nullifier={n} yours={mine.has(n)} />
      ))}
      <div>
        <PressDepth onClick={() => setOpen(!open)} depth={2} className="h-7! px-2.5! text-[12px]!">
          <Swap id={open ? "hide" : "show"}>{open ? "Hide annex" : "Show annex"}</Swap>
        </PressDepth>
      </div>
      <AnimatePresence initial={false}>
        {open && (
          <Collapse key="annex">
            <Annex txid={txid} mine={mine} />
          </Collapse>
        )}
      </AnimatePresence>
    </div>
  );
}

// Every DA block from the last one scanned down, newest first: a Shielded
// CSV block (one whose transactions carried sigils) in full, and each run of
// Mutinynet blocks without any as one quiet row, which opens to list them.
function chain(blocks, scanned) {
  const rows = [];
  let above = scanned ?? blocks[0]?.height;
  if (above === undefined) return rows;
  above += 1;
  for (const block of blocks) {
    if (above - 1 > block.height) rows.push({ key: `gap-${block.height}`, from: above - 1, to: block.height + 1 });
    rows.push({ key: `block-${block.height}`, block });
    above = block.height;
  }
  return rows;
}

const GAP_LIST_MAX = 50;

function Gap({ from, to }) {
  const [open, setOpen] = useState(false);
  const count = from - to + 1;
  const heights = Array.from({ length: Math.min(count, GAP_LIST_MAX) }, (_, i) => from - i);
  return (
    <motion.li layout="position" {...FADE} transition={SPRING} className="border-b border-dashed border-black px-3.5 py-2 dark:border-white">
      <PressDepth
        depth={0}
        tilt={2}
        onClick={() => setOpen(!open)}
        wrapperClassName="w-full"
        className={`${GHOST} w-full justify-between! text-[12px]! font-normal!`}
      >
        <span className="tabular-nums">
          {count === 1 ? `Block ${formatDigits(from)}` : `Blocks ${formatDigits(from)} – ${formatDigits(to)}`}
        </span>
        <span>{count === 1 ? "no sigils" : `${count} blocks, no sigils`}</span>
      </PressDepth>
      <AnimatePresence initial={false}>
        {open && (
          <Collapse key="heights">
            <div className="flex flex-col pt-1 text-[12px] tabular-nums">
              {heights.map((h) => (
                <span key={h}>{formatDigits(h)}</span>
              ))}
              {count > GAP_LIST_MAX && <span>… {count - GAP_LIST_MAX} more</span>}
            </div>
          </Collapse>
        )}
      </AnimatePresence>
    </motion.li>
  );
}

function Landed({ blocks, scanned, mine, more, onMore }) {
  if (!blocks.length && scanned === undefined) return <Frame><Empty>No sigils have landed yet</Empty></Frame>;
  return (
    <Frame>
      <ul className="relative">
        <AnimatePresence initial={false} mode="popLayout">
          {chain(blocks, scanned).map((row) =>
            row.block ? (
              <Row key={row.key}>
                <div className="flex items-baseline justify-between">
                  <span className="text-[15px] font-semibold tabular-nums">Block {formatDigits(row.block.height)}</span>
                  <span className="text-[12px] font-medium">
                    {sigils(row.block.txs.reduce((n, tx) => n + tx.nullifiers.length, 0))}
                  </span>
                </div>
                <div className="text-[11.5px]">Shielded CSV block</div>
                {row.block.txs.map((tx) => (
                  <Tx key={tx.txid} txid={tx.txid} nullifiers={tx.nullifiers} mine={mine} />
                ))}
              </Row>
            ) : (
              <Gap key={row.key} from={row.from} to={row.to} />
            ),
          )}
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
  if (!queued.length && !in_flight) {
    return <Frame><Empty>Nothing pending</Empty></Frame>;
  }
  return (
    <Frame>
      <ul className="relative">
        <AnimatePresence initial={false} mode="popLayout">
          {in_flight && (
            <Row key={`mempool-${in_flight.nullifiers.join()}`}>
              <div className="flex items-baseline justify-between">
                <span className="text-[14px] font-medium">{in_flight.txids.length ? "In the mempool" : "Being sent"}</span>
                <span className="text-[12px]">{sigils(in_flight.nullifiers.length)}</span>
              </div>
              <div className="mt-1.5 flex flex-col gap-0.5">
                {in_flight.txids.length ? (
                  in_flight.txids.map((txid, i) => (
                    <Tx key={txid} txid={txid} nullifiers={i === 0 ? in_flight.nullifiers : []} mine={mine} />
                  ))
                ) : (
                  in_flight.nullifiers.map((n) => <Sigil key={n} nullifier={n} yours={mine.has(n)} />)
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
              <div className="mt-1.5 flex flex-col gap-0.5">
                {queued.map((n) => (
                  <Sigil key={n} nullifier={n} yours={mine.has(n)} />
                ))}
              </div>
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
  const asked = useRef(new Set());
  const queued = new Set(pending.queued);
  const flying = new Set(pending.in_flight?.nullifiers ?? []);
  const list = [...mine];
  const loaded = useMemo(() => {
    const at = {};
    for (const block of blocks) for (const tx of block.txs) for (const n of tx.nullifiers) at[n] = { height: block.height, txid: tx.txid };
    return at;
  }, [blocks]);
  const where = (n) => loaded[n] ?? found[n];
  useEffect(() => {
    let cancelled = false;
    (async () => {
      for (const n of list) {
        if (where(n) || queued.has(n) || flying.has(n) || asked.current.has(n)) continue;
        asked.current.add(n);
        const location = await get(`/publication/${n}`).catch(() => null);
        if (!cancelled && location) setFound((all) => ({ ...all, [n]: location }));
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [list.join(), loaded, pending]);
  if (!list.length) {
    return (
      <Frame>
        <Empty>No sigils from this wallet yet</Empty>
      </Frame>
    );
  }
  const state = (n) =>
    where(n) ? `Block ${formatDigits(where(n).height)}` : flying.has(n) ? "In the mempool" : queued.has(n) ? "Preconfirmed" : "Not landed yet";
  return (
    <Frame>
      <ul className="relative">
        <AnimatePresence initial={false} mode="popLayout">
          {list.map((n) => (
            <Row key={n}>
              <div className={`flex items-baseline justify-between ${n === focus ? "font-semibold" : ""}`}>
                <span className="font-mono text-[12.5px]" title={n}>
                  {short(n)}
                </span>
                <span className="text-[13px] font-medium">
                  <Swap id={state(n)}>{state(n)}</Swap>
                </span>
              </div>
              {where(n) && (
                <div className="text-[12px]">
                  <TxLink txid={where(n).txid} />
                </div>
              )}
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
  const select = (next) => {
    const order = (value) => TABS.findIndex((t) => t.value === value);
    setView((prev) => ({ tab: next, dir: order(next) < order(prev.tab) ? -1 : 1 }));
  };
  const waiting = pending.queued.length + (pending.in_flight?.nullifiers.length ?? 0);

  return (
    <main className="mx-auto flex h-dvh max-w-[480px] flex-col justify-center px-4 pb-[max(12px,env(safe-area-inset-bottom))] pt-[max(12px,env(safe-area-inset-top))]">
      <div className="flex h-full max-h-[620px] min-h-0 flex-col">
        <section className="flex h-[92px] shrink-0 flex-col items-center justify-center gap-1 pb-4">
          <motion.div initial={false} animate={{ opacity: status ? 1 : 0 }} transition={IN} className="flex items-baseline text-[34px] leading-none">
            <ValueFlash value={status?.scanned_height ?? blocks[0]?.height ?? 0} format={formatDigits} label="Last scanned block" className="px-0! py-0! text-[1em]! leading-none! font-semibold! tracking-tight" />
          </motion.div>
          <div className="h-5 text-[13px]">
            <Swap id={error || "ok"}>
              {error ||
                `Last block scanned${waiting ? ` · ${waiting} pending` : ""}`}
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
                <Landed blocks={blocks} scanned={status?.scanned_height ?? undefined} mine={mine} more={more && blocks.length >= PAGE} onMore={loadMore} />
              )}
              {tab === "pending" && <Pending pending={pending} mine={mine} />}
              {tab === "yours" && <Yours mine={mine} blocks={blocks} pending={pending} focus={focus} />}
            </Pane>
          </AnimatePresence>
        </div>
        <div className="mt-3 flex justify-center">
          <PressDepth depth={0} onClick={() => location.assign("/")} className={TEXT_ACTION}>
            Back to the wallet
          </PressDepth>
        </div>
      </div>
    </main>
  );
}

createRoot(document.getElementById("root")).render(
  <MotionConfig reducedMotion="user">
    <Explorer />
  </MotionConfig>,
);
