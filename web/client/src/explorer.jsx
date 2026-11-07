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

import { useCallback, useEffect, useMemo, useState } from "react";
import { createRoot } from "react-dom/client";
import { AnimatePresence, MotionConfig, motion, useReducedMotion } from "motion/react";
import { PressDepth } from "./components/interior/press-depth";
import { SegmentedControl } from "./components/interior/segmented-control";
import { ValueFlash } from "./components/interior/value-flash";
import { FADE, IN, Pane, SPRING, Swap } from "./motion.jsx";
import { formatDigits } from "./shell.jsx";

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
      setPending(p);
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

  const loadMore = async () => {
    const before = blocks[blocks.length - 1]?.height;
    const page = await get(`/blocks?limit=${PAGE}${before ? `&before=${before}` : ""}`);
    setBlocks((loaded) => [...loaded, ...page.filter((b) => !loaded.some((l) => l.height === b.height))]);
    if (page.length < PAGE) setMore(false);
  };

  return { status, blocks, pending, error, more, loadMore };
}

function TxLink({ txid }) {
  const text = `tx ${short(txid)}`;
  return DA_EXPLORER ? (
    <a href={`${DA_EXPLORER}/tx/${txid}`} target="_blank" rel="noreferrer" className="underline-offset-2 hover:underline">
      {text}
    </a>
  ) : (
    <span>{text}</span>
  );
}

function Sigil({ nullifier, yours }) {
  return (
    <div className="flex items-center justify-between gap-2 font-mono text-[12.5px]">
      <span title={nullifier}>{short(nullifier)}</span>
      {yours && <span className="rounded-[6px] border border-current px-1.5 font-sans text-[11px] font-medium">Yours</span>}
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

function Landed({ blocks, mine, more, onMore }) {
  if (!blocks.length) return <Frame><Empty>No sigils have landed yet</Empty></Frame>;
  return (
    <Frame>
      <ul className="relative">
        <AnimatePresence initial={false} mode="popLayout">
          {blocks.map((block) => (
            <Row key={block.height}>
              <div className="flex items-baseline justify-between">
                <span className="text-[14px] font-medium tabular-nums">Block {formatDigits(block.height)}</span>
                <span className="text-[12px]">
                  {sigils(block.txs.reduce((n, tx) => n + tx.nullifiers.length, 0))}
                </span>
              </div>
              {block.txs.map((tx) => (
                <div key={tx.txid} className="mt-1.5 flex flex-col gap-0.5">
                  <div className="text-[12px]">
                    <TxLink txid={tx.txid} />
                  </div>
                  {tx.nullifiers.map((n) => (
                    <Sigil key={n} nullifier={n} yours={mine.has(n)} />
                  ))}
                </div>
              ))}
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
  if (!queued.length && !in_flight) {
    return <Frame><Empty>Nothing on its way: every sigil the publisher accepted has landed</Empty></Frame>;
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
                {in_flight.txids.map((txid) => (
                  <div key={txid} className="text-[12px]">
                    <TxLink txid={txid} />
                  </div>
                ))}
                {in_flight.nullifiers.map((n) => (
                  <Sigil key={n} nullifier={n} yours={mine.has(n)} />
                ))}
              </div>
            </Row>
          )}
          {queued.length > 0 && (
            <Row key="queued">
              <div className="flex items-baseline justify-between">
                <span className="text-[14px] font-medium">Preconfirmed</span>
                <span className="text-[12px]">{sigils(queued.length)}</span>
              </div>
              <p className="text-[12px]">Accepted with a receipt, waiting for the next bundle</p>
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
// mempool, else wherever the publication index found it.
function Yours({ mine, pending, focus }) {
  const [found, setFound] = useState({});
  const queued = new Set(pending.queued);
  const flying = new Set(pending.in_flight?.nullifiers ?? []);
  const list = [...mine];
  useEffect(() => {
    let cancelled = false;
    (async () => {
      for (const n of list) {
        if (found[n]) continue;
        const location = await get(`/publication/${n}`).catch(() => null);
        if (!cancelled && location) setFound((all) => ({ ...all, [n]: location }));
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [list.join(), pending]);
  if (!list.length) {
    return (
      <Frame>
        <Empty>No sigils from this browser's wallet yet. Its sigils show here once it has sent a payment.</Empty>
      </Frame>
    );
  }
  const state = (n) =>
    found[n] ? `Block ${formatDigits(found[n].height)}` : flying.has(n) ? "In the mempool" : queued.has(n) ? "Preconfirmed" : "Not landed yet";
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
              {found[n] && (
                <div className="text-[12px]">
                  <TxLink txid={found[n].txid} />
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
  const focus = decodeURIComponent(location.hash.slice(1));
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
                `Last block scanned${status?.marker ? ` · marker ${status.marker}` : ""}${waiting ? ` · ${waiting} on the way` : ""}`}
            </Swap>
          </div>
        </section>
        <div className="py-3">
          <SegmentedControl label="Explorer" options={TABS} value={tab} onValueChange={select} className="w-full" />
        </div>
        <div className="relative flex min-h-0 flex-1 flex-col">
          <AnimatePresence initial={false} mode="popLayout" custom={shift}>
            <Pane key={tab} dir={shift}>
              {tab === "landed" && <Landed blocks={blocks} mine={mine} more={more && blocks.length >= PAGE} onMore={loadMore} />}
              {tab === "pending" && <Pending pending={pending} mine={mine} />}
              {tab === "yours" && <Yours mine={mine} pending={pending} focus={focus} />}
            </Pane>
          </AnimatePresence>
        </div>
        <div className="mt-3 flex justify-center">
          <a href="/" className="text-[13px] underline-offset-2 hover:underline">
            Back to the wallet
          </a>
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
