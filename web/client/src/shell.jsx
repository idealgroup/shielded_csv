// The wallet screen's frame: each tab's top section, the tab's pane, the tab
// bar, and under it the row of Contacts, Explorer and Settings. index.html also carries it prerendered with a new wallet's Activity
// (build.mjs), so Create on a first visit shows the wallet at once, before
// any script has run.

import { createContext, useCallback, useContext, useRef, useState } from "react";
import { AnimatePresence, motion } from "motion/react";
import { HoldToConfirm } from "./components/interior/hold-to-confirm";
import { PressDepth } from "./components/interior/press-depth";
import { SegmentedControl } from "./components/interior/segmented-control";
import { ValueFlash } from "./components/interior/value-flash";
import { Fade, IN, SPRING, Swap } from "./motion.jsx";

export const TABS = [
  { value: "activity", label: "Activity" },
  { value: "send", label: "Send" },
  { value: "request", label: "Request" },
];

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
  return "₿ " + Number(amount).toLocaleString("en-US").replace(/,/g, " ");
}

// The frame's height on the smallest phone it is made for, and what its width
// may be at most for the height it gets: one width rules the page (the tab
// bar, Request's card, the lists, the pads), so on a screen too short for the
// frame it narrows as a whole, Request's code with it, rather than scrolling.
// A taller screen gives the extra height to the pane. The
// card takes the frame's height less the top section, the tab bar, the row
// under it and the gaps, and holds its code under a notch of 52 px with 8 px
// of padding each way: a frame `h` tall fits a code of at least `h - 178` a
// side, in a card 18 px wider.
const FRAME_HEIGHT = 524;
const widthFor = (height) => Math.min(364, Math.max(260, height - 160));

export function WalletFrame({ tab, onSelect, top, action, foot, full = false, children }) {
  // The page never scrolls: the wallet fills the screen (up to 620 px, centred
  // beyond that), and what a taller screen adds goes to the pane, not to the
  // padding above and below; the top section, the tab bar and the row under
  // it keep their sizes. Each tab's top section, its pane, then, where the
  // thumb is, the tab bar, and under it one row: the tab's own Contacts and
  // Settings toggles at its ends (`foot`, `PeopleToggles`) and the Explorer
  // link centred between them. A pane scrolls inside if it must.
  // The full frame's width until it is measured, as the prerendered page has it.
  const [maxWidth, setMaxWidth] = useState(widthFor(FRAME_HEIGHT));
  const frame = useCallback((el) => {
    if (!el) return;
    const fit = () => setMaxWidth(widthFor(el.getBoundingClientRect().height));
    fit();
    const watch = new ResizeObserver(fit);
    watch.observe(el);
    return () => watch.disconnect();
  }, []);
  return (
    <main className="mx-auto flex h-dvh max-w-[480px] flex-col justify-center px-4 pb-[max(12px,env(safe-area-inset-bottom))] pt-[max(12px,env(safe-area-inset-top))]">
      <div ref={frame} style={{ maxWidth }} className="mx-auto flex h-full w-full max-h-[620px] min-h-0 flex-col">
        {/* Clipped at the sides only, where the top sections slide in and out:
            a digit rolling above or below the line must not be cut. */}
        {/* `full`: the pane takes the top section's room too, as the contacts
            and the settings do, and gives it back when they close. */}
        <motion.div initial={false} animate={{ height: full ? 0 : 92, marginBottom: full ? 0 : 8 }} transition={SPRING}
          className={`wallet-frame-top relative shrink-0 ${full ? "overflow-hidden" : "overflow-x-clip"}`}>
          {top}
        </motion.div>
        {children}
        {/* `action` (My contact) at the tab bar's right end, on every tab. */}
        <div className="flex items-stretch gap-2 pt-4">
          <SegmentedControl label="Wallet" options={TABS} value={tab} onValueChange={onSelect} className="min-w-0 flex-1" />
          {action}
        </div>
        {/* Each tab's toggles are its own, so they cross-fade with the tab;
            being the same two on every tab, they stay where they are. The
            Explorer link stays put over the room they leave in the middle. */}
        <div className="relative mt-3 h-7 shrink-0 text-[12px]">
          <AnimatePresence initial={false}>
            {foot && (
              <Fade key={tab} className="absolute inset-0 flex items-center">
                {foot}
              </Fade>
            )}
          </AnimatePresence>
          <ExplorerLink />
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
      const style = getComputedStyle(el);
      const size = parseFloat(style.fontSize);
      // A stylesheet can lower the largest size (`--fit-max`, in px) where
      // the room is short; the fit to the width still applies under it.
      const cap = parseFloat(style.getPropertyValue("--fit-max")) || max;
      const natural = (el.scrollWidth * cap) / size;
      const next = room > 0 && natural > room ? Math.floor((cap * room * 10) / natural) / 10 : cap;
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

// `text` takes the figure's place (Request's "Any amount"); `label` names the
// digits.
export function Balance({ balance, usd, text, label = "Balance in ₿" }) {
  const figure = useFit(44);
  return (
    <section className="wallet-balance flex h-full w-full flex-col items-center justify-center gap-1">
      {/* Hidden only until a wallet without a cached balance first opens. */}
      {/* The ₿ and the digits are one unit, centred over the fiat value:
          ValueFlash's arrow slot on the right is taken out of the unit's
          width (the arrow shows beside it for a moment). */}
      <motion.div
        initial={false}
        animate={{ opacity: balance === null ? 0 : 1 }}
        transition={IN}
        aria-hidden={balance === null}
        ref={figure}
        className="inline-flex items-center whitespace-nowrap text-[44px] leading-none"
      >
        {text ? (
          <span className="font-semibold tracking-tight">{text}</span>
        ) : (
          <>
            <span aria-hidden className="pr-[0.2em] font-semibold tracking-tight">
              ₿
            </span>
            <ValueFlash value={balance ?? 0} format={formatDigits} label={label} className="-mr-[calc(1em+0.375rem)] px-0! py-0! text-[1em]! leading-none! font-semibold! tracking-tight" />
          </>
        )}
      </motion.div>
      <div className="h-5 text-[14px] text-black dark:text-white">{usd}</div>
    </section>
  );
}

export const CARD_AMOUNT_SIZE = 36;

// A card's frame. Inside a `BoxFrame` the card leaves it to the frame, which
// stays put while what it holds changes (`view`): the history, the contacts,
// the settings pages.
const BOX = "rounded-[12px] border border-black dark:border-white";
const Framed = createContext(false);
export const useBox = () => (useContext(Framed) ? "" : BOX);
export function BoxFrame({ view, children }) {
  return (
    <div className={`relative flex min-h-0 flex-1 flex-col overflow-hidden ${BOX}`}>
      <Framed.Provider value={true}>
        <AnimatePresence initial={false}>
          <Fade key={view} className="absolute inset-0 flex flex-col">
            {children}
          </Fade>
        </AnimatePresence>
      </Framed.Provider>
    </div>
  );
}

// The Activity pane's layout: the history in a closed frame filling the
// space, with `message` above its rows, which scroll inside (no scrollbar),
// and `foot`, a menu bar under the rows behind a line.
export function ActivityLayout({ message, history, foot }) {
  const box = useBox();
  return (
    <div className="flex min-h-0 flex-1 flex-col">
      <div className={`flex min-h-0 flex-1 flex-col overflow-hidden ${box}`}>
        {message}
        <div className="no-scrollbar min-h-0 flex-1 overflow-y-auto">{history}</div>
        {foot && <div className="flex shrink-0 items-center justify-end border-t border-black px-1.5 py-1 dark:border-white">{foot}</div>}
      </div>
    </div>
  );
}

// An empty list: an icon, one line and, if there is something to do, an action.
export function EmptyState({ icon, children, action }) {
  return (
    <div className="flex flex-col items-center gap-3 px-6 py-10 text-center text-[14px] text-black dark:text-white">
      <svg viewBox="0 -960 960 960" fill="currentColor" aria-hidden="true" className="size-7">
        <path d={icon} />
      </svg>
      <p>{children}</p>
      {action}
    </div>
  );
}

// A drop, for the faucet.
export const COINS_ICON = "M480-80q-133 0-226.5-92T160-400q0-62 26-117t71-104l223-219 223 219q45 49 71 104t26 117q0 136-93.5 228T480-80Z";

export const HISTORY_ICON =
  "M480-120q-138 0-240.5-91.5T122-440h82q14 104 92.5 172T480-200q117 0 198.5-81.5T760-480q0-117-81.5-198.5T480-760q-69 0-129 32t-101 88h110v80H120v-240h80v94q51-64 124.5-99T480-840q75 0 140.5 28.5t114 77q48.5 48.5 77 114T840-480q0 75-28.5 140.5t-77 114q-48.5 48.5-114 77T480-120Zm112-192L440-464v-216h80v184l128 128-56 56Z";

export function NoTransactions() {
  return <EmptyState icon={HISTORY_ICON}>No transactions yet</EmptyState>;
}

// A PressDepth without its border or depth, so an action reads as text and
// still gives under the finger.
export const TEXT_ACTION = "h-7! gap-1.5! border-0! px-1.5! text-[12px]! font-semibold!";

export const PERSON_ICON = "M480-480q-66 0-113-47t-47-113q0-66 47-113t113-47q66 0 113 47t47 113q0 66-47 113t-113 47ZM160-160v-112q0-34 17.5-62.5T224-378q62-31 126-46.5T480-440q66 0 130 15.5T736-378q29 15 46.5 43.5T800-272v112H160Zm80-80h480v-32q0-11-5.5-20T700-306q-54-27-109-40.5T480-360q-56 0-111 13.5T260-306q-9 5-14.5 14t-5.5 20v32Zm240-320q33 0 56.5-23.5T560-640q0-33-23.5-56.5T480-720q-33 0-56.5 23.5T400-640q0 33 23.5 56.5T480-560Zm0-80Zm0 400Z";
export const CLOSE_ICON = "m256-200-56-56 224-224-224-224 56-56 224 224 224-224 56 56-224 224 224 224-56 56-224-224-224 224Z";
export const SETTINGS_ICON =
  "m370-80-16-128q-13-5-24.5-12T307-235l-119 50L78-375l103-78q-1-7-1-13.5v-27q0-6.5 1-13.5L78-585l110-190 119 50q11-8 23-15t24-12l16-128h220l16 128q13 5 24.5 12t22.5 15l119-50 110 190-103 78q1 7 1 13.5v27q0 6.5-2 13.5l103 78-110 190-118-50q-11 8-23 15t-24 12L590-80H370Zm70-80h79l14-106q31-8 57.5-23.5T639-327l99 41 39-68-86-65q5-14 7-29.5t2-31.5q0-16-2-31.5t-7-29.5l86-65-39-68-99 42q-22-23-48.5-38.5T533-694l-13-106h-79l-14 106q-31 8-57.5 23.5T321-633l-99-41-39 68 86 64q-5 15-7 30t-2 32q0 16 2 31t7 30l-86 65 39 68 99-42q22 23 48.5 38.5T427-266l13 106Zm42-180q58 0 99-41t41-99q0-58-41-99t-99-41q-59 0-99.5 41T342-480q0 58 40.5 99t99.5 41Zm-2-140Z";

// An action as text with its icon. `fit`: it gives way in a row too narrow
// for it, its label cut short.
export function TextAction({ icon, onClick, disabled, children, label, pressed, fit = false }) {
  return (
    <PressDepth depth={0} onClick={onClick} disabled={disabled} aria-label={label} aria-pressed={pressed} wrapperClassName={fit ? "min-w-0 max-w-full" : "shrink-0"} className={`${TEXT_ACTION} ${fit ? "min-w-0 max-w-full" : ""}`}>
      <Swap id={icon} className="shrink-0">
        <svg viewBox="0 -960 960 960" fill="currentColor" aria-hidden="true" className="size-[20px]"><path d={icon} /></svg>
      </Swap>
      <Swap id={String(children)} className={fit ? "min-w-0" : ""}>{fit ? <span className="min-w-0 truncate">{children}</span> : children}</Swap>
    </PressDepth>
  );
}

// The room the Explorer link has in the middle of the row under the tab
// bar, which the toggles at its ends leave free: 80 px, `w-20` and `gap-20`,
// so that the toggles keep their whole labels on the narrowest frame.
const EXPLORER_ROOM = "w-20";

// The two toggles in the row under the tab bar, on every tab and every
// screen of it: Contacts at the left (`back`, an icon and a label, once the
// contacts show, to go back to what was there) and Settings at the right
// (Close while they show; `settingsLabel` names it until then). They say by
// their text and icon what a tap does. Each takes half the row less the
// Explorer link's room, and cuts its label short rather than reach it.
export function PeopleToggles({ contacts, back, settingsOn, settingsLabel = "Request settings", disabled = false, onContacts, onSettings }) {
  return (
    <span className="flex w-full min-w-0 items-center gap-20">
      <span className="flex min-w-0 flex-1 justify-start">
        <TextAction fit icon={contacts ? back.icon : PERSON_ICON} label={contacts ? back.aria : "Contacts"} pressed={contacts} disabled={disabled} onClick={onContacts}>
          {contacts ? back.label : "Contacts"}
        </TextAction>
      </span>
      <span className="flex min-w-0 flex-1 justify-end">
        <TextAction fit icon={settingsOn ? CLOSE_ICON : SETTINGS_ICON} label={settingsOn ? "Close settings" : settingsLabel} pressed={settingsOn} disabled={disabled} onClick={onSettings}>
          {settingsOn ? "Close" : "Settings"}
        </TextAction>
      </span>
    </span>
  );
}


// Network-specific actions at the bottom of the history card.
export function ActivityFoot({ withdraw, more }) {
  return (
    <>
      {more}
      {withdraw}
    </>
  );
}

// Get coins, in the history card's foot: the faucet's page.
export function GetCoinsLink({ onClick }) {
  return (
    <PressDepth depth={0} wrapperClassName="mr-auto" onClick={onClick} className={TEXT_ACTION}>
      <svg viewBox="0 -960 960 960" fill="currentColor" aria-hidden="true" className="size-[20px]">
        <path d={COINS_ICON} />
      </svg>
      Get coins
    </PressDepth>
  );
}

// The block explorer, a text link centred in the row under the tab bar on
// every tab, between the tab's toggles, as the explorer's own "To Wallet" is
// under its card.
export function ExplorerLink() {
  return (
    <div className={`absolute inset-y-0 left-1/2 flex -translate-x-1/2 items-center justify-center ${EXPLORER_ROOM}`}>
      <PressDepth depth={0} onClick={() => location.assign("/explorer")} className={TEXT_ACTION}>
        <svg viewBox="0 -960 960 960" fill="currentColor" aria-hidden="true" className="size-[14px]">
          <path d={EXPLORE_ICON} />
        </svg>
        Explorer
      </PressDepth>
    </div>
  );
}

// Withdraw to Bitcoin: opens Send for a Bitcoin address.
export function WithdrawButton({ onClick }) {
  return (
    <PressDepth depth={0} wrapperClassName="ml-auto" onClick={onClick} className={TEXT_ACTION}>
      <svg viewBox="0 -960 960 960" fill="currentColor" aria-hidden="true" className="size-[20px]">
        <path d={WITHDRAW_ICON} />
      </svg>
      Withdraw
    </PressDepth>
  );
}

const WITHDRAW_ICON = "m216-160-56-56 464-464H360v-80h400v400h-80v-264L216-160Z";

export const EXPLORE_ICON =
  "m300-300 280-80 80-280-280 80-80 280Zm180-120q-25 0-42.5-17.5T420-480q0-25 17.5-42.5T480-540q25 0 42.5 17.5T540-480q0 25-17.5 42.5T480-420Zm0 340q-83 0-156-31.5T197-197q-54-54-85.5-127T80-480q0-83 31.5-156T197-763q54-54 127-85.5T480-880q83 0 156 31.5T763-763q54 54 85.5 127T880-480q0 83-31.5 156T763-197q-54 54-127 85.5T480-80Zm0-80q133 0 226.5-93.5T800-480q0-133-93.5-226.5T480-800q-133 0-226.5 93.5T160-480q0 133 93.5 226.5T480-160Zm0-320Z";

// At the foot, behind a hold: backing up is rare, and holding guards the
// 12 words against an accidental tap.
export function BackupWordsButton({ onClick }) {
  return (
    <HoldToConfirm
      onConfirm={onClick}
      duration={1000}
      resetAfter={600}
      confirmLabel="Backup"
      className="h-11! w-full justify-items-start! rounded-none! border-0! px-3.5! text-[14px]! [&>span[aria-hidden]]:justify-items-start! [&>span[aria-hidden]]:px-3.5!"
    >
      <span className="flex items-center gap-2">
        <svg viewBox="0 -960 960 960" fill="currentColor" aria-hidden="true" className="size-[20px]">
          <path d={KEY_ICON} />
        </svg>
        Hold for backup
      </span>
    </HoldToConfirm>
  );
}

const KEY_ICON =
  "M280-400q-33 0-56.5-23.5T200-480q0-33 23.5-56.5T280-560q33 0 56.5 23.5T360-480q0 33-23.5 56.5T280-400Zm0 160q-100 0-170-70T40-480q0-100 70-170t170-70q67 0 121.5 33t86.5 87h352l120 120-180 180-80-60-80 60-85-60h-47q-32 54-86.5 87T280-240Zm0-80q56 0 98.5-34t56.5-86h125l58 41 82-61 71 55 75-75-40-40H435q-14-52-56.5-86T280-640q-66 0-113 47t-47 113q0 66 47 113t113 47Z";

// A new wallet's Activity, as the prerendered shell shows it. `withdraw`:
// the network has a bridge, so the foot offers Withdraw.
export function NewWalletShell({ balance, withdraw = false }) {
  const nothing = () => {};
  return (
    <WalletFrame
      tab="activity"
      onSelect={() => {}}
      // My contact's place, kept so the tabs keep their width when the app takes over.
      action={<span aria-hidden className="w-11 shrink-0" />}
      top={<Balance balance={balance} usd="" />}
      foot={<PeopleToggles contacts={false} back={{ icon: HISTORY_ICON, label: "History", aria: "Show the history" }} settingsOn={false} onContacts={nothing} onSettings={nothing} />}
    >
      <div className="flex min-h-0 flex-1 flex-col">
        <ActivityLayout history={<NoTransactions />} foot={<ActivityFoot withdraw={withdraw ? <WithdrawButton onClick={nothing} /> : null} />} />
      </div>
    </WalletFrame>
  );
}
