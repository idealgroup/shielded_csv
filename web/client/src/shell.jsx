// The wallet screen's frame: each tab's top section, then the tab bar, then
// the tab's pane. index.html also carries it prerendered with a new wallet's Activity
// (build.mjs), so Create on a first visit shows the wallet at once, before
// any script has run.

import { useCallback, useRef } from "react";
import { AnimatePresence, motion } from "motion/react";
import { HoldToConfirm } from "./components/interior/hold-to-confirm";
import { PressDepth } from "./components/interior/press-depth";
import { SegmentedControl } from "./components/interior/segmented-control";
import { ValueFlash } from "./components/interior/value-flash";
import { IN, SPRING, Slide } from "./motion.jsx";

export const TABS = [
  { value: "activity", label: "Activity" },
  { value: "request", label: "Request" },
  { value: "send", label: "Send" },
];

// The currency sign before amounts: ₿ in the web wallet; the mini-app
// (`XDC`, a build-time define) shows a plain $, the figures unchanged.
export const SIGN = XDC ? "$" : "₿";

export function formatDigits(amount) {
  return Number(amount).toLocaleString("en-US").replace(/,/g, "\u2009");
}

// The system's file picker, from within a tap: the input it needs is made
// for the moment and removed once a file is chosen, or none is. A browser
// without the cancel event leaves the last one behind until the next pick.
let picking = null;

export function pickFile(accept) {
  picking?.remove();
  return new Promise((resolve) => {
    const input = document.createElement("input");
    picking = input;
    input.type = "file";
    if (accept) input.accept = accept;
    input.hidden = true;
    const done = (file) => {
      input.remove();
      resolve(file);
    };
    input.onchange = () => done(input.files[0] ?? null);
    input.oncancel = () => done(null);
    document.body.append(input);
    input.click();
  });
}

export function formatBtc(amount) {
  return `${SIGN} ` + Number(amount).toLocaleString("en-US").replace(/,/g, " ");
}

export function WalletFrame({ tab, dir = 1, onSelect, top, corner = null, cornerLeft = null, foot, children }) {
  // The page never scrolls: the wallet is a block as tall as a small phone's
  // screen allows, centred, so a taller screen pads it above and below rather
  // than stretching it. Each tab's top section, its pane, the tab's own two
  // actions left and right (`foot`: Activity's backup and explorer, Request's
  // import and history), and at the bottom, where the thumb is, the tab bar,
  // with nothing under it. The frame's fixed height keeps the bar in place
  // whatever the foot takes; a pane scrolls inside if it must.
  return (
    <main className="mx-auto flex h-dvh max-w-[480px] flex-col justify-center px-4 pb-[max(12px,env(safe-area-inset-bottom))] pt-[max(12px,env(safe-area-inset-top))]">
      <div className="flex h-full max-h-[524px] min-h-0 flex-col">
        {/* Clipped at the sides only, where the top sections slide in and out:
            a digit rolling above or below the line must not be cut. */}
        <div className="relative h-[92px] shrink-0 overflow-x-clip">
          {top}
          {/* Buttons in the top corners (the mini-app's Backup key at the
              left, its Contacts at the right), on every tab. */}
          {cornerLeft && <div className="absolute top-0 left-0 z-10">{cornerLeft}</div>}
          {corner && <div className="absolute top-0 right-0 z-10">{corner}</div>}
        </div>
        <div className="h-2 shrink-0" />
        {children}
        {/* A tab without links (Send) gives their row to its pane; the frame's
            height keeps the tab bar where it is either way. */}
        <motion.div initial={false} animate={{ height: foot ? 36 : 8 }} transition={SPRING} className="relative mt-1 shrink-0 overflow-hidden">
          <AnimatePresence initial={false} custom={dir}>
            {foot && (
              <Slide key={tab} dir={dir} className="absolute inset-0 flex items-center justify-between text-[12.5px]">
                {foot}
              </Slide>
            )}
          </AnimatePresence>
        </motion.div>
        <div className="pt-1">
          <SegmentedControl label="Wallet" options={TABS} value={tab} onValueChange={onSelect} className="w-full" />
        </div>
      </div>
    </main>
  );
}

// A ref for an inline box on one line that keeps it at `max` pixels or
// smaller, as wide as `bound(el)` (its parent by default) allows, less
// `inset` pixels: a large amount shrinks rather than wrapping or being cut
// off. It fits again when its content or the space for it changes size.
export function useFit(max, bound = (el) => el.parentElement, inset = 0) {
  const stop = useRef(null);
  return useCallback((el) => {
    stop.current?.();
    stop.current = null;
    if (!el) return;
    const box = bound(el);
    let frame = 0;
    // Its width scales with its size, so the width at `max` follows from the
    // width now; the size is written only when it changes.
    const fit = () => {
      const { paddingLeft, paddingRight } = getComputedStyle(box);
      const room = box.clientWidth - parseFloat(paddingLeft) - parseFloat(paddingRight) - inset;
      const size = parseFloat(getComputedStyle(el).fontSize);
      const natural = (el.scrollWidth * max) / size;
      const next = room > 0 && natural > room ? Math.floor((max * room * 10) / natural) / 10 : max;
      if (Math.abs(next - size) > 0.05) el.style.fontSize = `${next}px`;
    };
    fit();
    // On the next frame: a size written inside the observer would resize what it watches.
    const watch = new ResizeObserver(() => {
      cancelAnimationFrame(frame);
      frame = requestAnimationFrame(fit);
    });
    watch.observe(el);
    watch.observe(box);
    stop.current = () => {
      cancelAnimationFrame(frame);
      watch.disconnect();
    };
  }, [max]);
}

export function Balance({ balance, usd }) {
  const figure = useFit(44);
  return (
    <section className="flex h-full flex-col items-center justify-center gap-1 pb-4">
      {/* Hidden only until a wallet without a cached balance first opens. */}
      {/* The ₿ sits in a slot as wide as ValueFlash's arrow slot on the
          right, so the digits themselves are centred over the fiat value. */}
      <motion.div
        initial={false}
        animate={{ opacity: balance === null ? 0 : 1 }}
        transition={IN}
        aria-hidden={balance === null}
        ref={figure}
        className="inline-flex items-center whitespace-nowrap text-[44px] leading-none"
      >
        <span aria-hidden className="w-[calc(1em+0.375rem)] pr-[0.2em] text-right font-semibold tracking-tight">
          {SIGN}
        </span>
        <ValueFlash value={balance ?? 0} format={formatDigits} label={`Balance in ${SIGN}`} className="px-0! py-0! text-[1em]! leading-none! font-semibold! tracking-tight" />
      </motion.div>
      <div className="h-5 text-[14px] text-black dark:text-white">{usd}</div>
    </section>
  );
}

// The Activity pane's layout: notices on top, then the history in a closed
// frame filling the space left, its rows scrolling inside (no scrollbar). A
// notice brings its own space below it, so it can open and close without a
// gap jumping.
export function ActivityLayout({ top, history }) {
  return (
    <div className="flex min-h-0 flex-1 flex-col">
      {top}
      <div className="no-scrollbar min-h-0 flex-1 overflow-y-auto rounded-[12px] border border-black dark:border-white">
        {history}
      </div>
    </div>
  );
}

export function NoTransactions() {
  return <p className="py-10 text-center text-[13px] text-black dark:text-white">No transactions yet</p>;
}

// A PressDepth without its border or depth, so an action reads as text and
// still gives under the finger.
export const TEXT_ACTION = "h-7! gap-1.5! border-0! px-1.5! text-[12.5px]! font-semibold!";

// Activity's foot: the backup on the left, the explorer on the right, and
// between them the faucet's Get coins when the network has a faucet. The
// mini-app (`XDC`, a build-time define) has no explorer: the sandbox cannot
// reach the node; its right corner is `contacts`, opening its address book.
export function WalletCorners({ backup, faucet = null, contacts = null }) {
  return (
    <>
      {backup}
      {faucet}
      {XDC && contacts}
      {!XDC && (
        <PressDepth depth={0} onClick={() => location.assign("/explorer")} className={TEXT_ACTION}>
          <svg viewBox="0 -960 960 960" fill="currentColor" aria-hidden="true" className="size-[14px]">
            <path d={EXPLORE_ICON} />
          </svg>
          Explorer
        </PressDepth>
      )}
    </>
  );
}

// What Get coins shows, also on the prerendered shell.
export function GetCoinsAction(props) {
  return (
    <PressDepth depth={0} className={TEXT_ACTION} {...props}>
      <svg viewBox="0 -960 960 960" fill="currentColor" aria-hidden="true" className="size-[14px]">
        <path d={FAUCET_ICON} />
      </svg>
      Get coins
    </PressDepth>
  );
}

const FAUCET_ICON =
  "M440-280h80v-40h40q17 0 28.5-11.5T600-360v-120q0-17-11.5-28.5T560-520H440v-40h160v-80h-80v-40h-80v40h-40q-17 0-28.5 11.5T360-600v120q0 17 11.5 28.5T400-440h120v40H360v80h80v40ZM160-160q-33 0-56.5-23.5T80-240v-480q0-33 23.5-56.5T160-800h640q33 0 56.5 23.5T880-720v480q0 33-23.5 56.5T800-160H160Zm0-80h640v-480H160v480Zm0 0v-480 480Z";

const EXPLORE_ICON =
  "m300-300 280-80 80-280-280 80-80 280Zm180-120q-25 0-42.5-17.5T420-480q0-25 17.5-42.5T480-540q25 0 42.5 17.5T540-480q0 25-17.5 42.5T480-420Zm0 340q-83 0-156-31.5T197-197q-54-54-85.5-127T80-480q0-83 31.5-156T197-763q54-54 127-85.5T480-880q83 0 156 31.5T763-763q54 54 85.5 127T880-480q0 83-31.5 156T763-197q-54 54-127 85.5T480-80Zm0-80q133 0 226.5-93.5T800-480q0-133-93.5-226.5T480-800q-133 0-226.5 93.5T160-480q0 133 93.5 226.5T480-160Zm0-320Z";

// At the foot, behind a hold: backing up is rare, and holding guards the
// 12 words against an accidental tap.
export function BackupWordsButton({ onClick, onAbort, compact = false }) {
  // `compact`: the key, held, for a corner of the frame (the mini-app has it
  // at the top left of every tab), with "hold" written under it so no one
  // taps and waits; `onAbort` when it is let go early (a tap), for a hint.
  // With the depth the pressable buttons have (PressDepth, 4 px): a backing
  // under the face, which sinks onto it while held.
  if (compact)
    return (
      <span className="relative inline-block pb-[4px]">
        <span aria-hidden className="absolute inset-x-0 top-[4px] bottom-0 rounded-[9px] bg-black dark:bg-white" />
        <HoldToConfirm
          onConfirm={onClick}
          onAbort={onAbort}
          duration={1000}
          resetAfter={600}
          confirmLabel=""
          label="Hold for backup"
          faceClassName="px-0"
          className="relative h-8! w-8! px-0! transition-transform duration-100 active:translate-y-[4px]"
        >
          <span className="flex flex-col items-center leading-none">
            <svg viewBox="0 -960 960 960" fill="currentColor" aria-hidden="true" className="size-[14px]">
              <path d={KEY_ICON} />
            </svg>
            <span className="text-[8px] font-semibold tracking-wide uppercase">hold</span>
          </span>
        </HoldToConfirm>
      </span>
    );
  return (
    <HoldToConfirm
      onConfirm={onClick}
      duration={1000}
      resetAfter={600}
      confirmLabel="Backup"
      className="h-7! border-0! bg-transparent! px-1.5! text-[12.5px]! font-semibold! dark:bg-transparent!"
    >
      <span className="flex items-center gap-2">
        <svg viewBox="0 -960 960 960" fill="currentColor" aria-hidden="true" className="size-[14px]">
          <path d={KEY_ICON} />
        </svg>
        Hold for backup
      </span>
    </HoldToConfirm>
  );
}

export const KEY_ICON =
  "M280-400q-33 0-56.5-23.5T200-480q0-33 23.5-56.5T280-560q33 0 56.5 23.5T360-480q0 33-23.5 56.5T280-400Zm0 160q-100 0-170-70T40-480q0-100 70-170t170-70q67 0 121.5 33t86.5 87h352l120 120-180 180-80-60-80 60-85-60h-47q-32 54-86.5 87T280-240Zm0-80q56 0 98.5-34t56.5-86h125l58 41 82-61 71 55 75-75-40-40H435q-14-52-56.5-86T280-640q-66 0-113 47t-47 113q0 66 47 113t113 47Z";

// A new wallet's Activity, as the prerendered shell shows it.
export function NewWalletShell({ balance, faucet }) {
  return (
    <WalletFrame
      tab="activity"
      onSelect={() => {}}
      top={<Balance balance={balance} usd="" />}
      foot={<WalletCorners backup={<BackupWordsButton onClick={() => {}} />} faucet={faucet && <GetCoinsAction />} />}
    >
      <div className="flex min-h-0 flex-1 flex-col">
        <ActivityLayout history={<NoTransactions />} />
      </div>
    </WalletFrame>
  );
}
