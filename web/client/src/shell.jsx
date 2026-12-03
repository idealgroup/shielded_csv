// The wallet frame and Home, shared by the app and the prerender.

import { createContext, useCallback, useContext, useEffect, useRef, useState } from "react";
import { AnimatePresence, motion } from "motion/react";
import { HoldToConfirm } from "./components/interior/hold-to-confirm";
import { PressDepth } from "./components/interior/press-depth";
import { ValueFlash } from "./components/interior/value-flash";
import { Fade, IN, Swap } from "./motion.jsx";

// Home's top row: Contacts at the left, Settings at the right, drawn on
// a 24-unit grid as strokes.
const CONTACTS_ICON = "M16 21v-2a4 4 0 0 0-4-4H6a4 4 0 0 0-4 4v2m20 0v-2a4 4 0 0 0-3-4m-3-12a4 4 0 0 1 0 8M13 7a4 4 0 1 1-8 0 4 4 0 0 1 8 0Z";
const SETTINGS_ICON = "M4 7h16M4 17h16M9 4v6m6 4v6";

// A QR code in a viewfinder: Home's scan button, and Send's and Add
// contact's scanners.
export const SCAN_ICON = "M80-680v-200h200v80H160v120H80Zm0 600v-200h80v120h120v80H80Zm600 0v-80h120v-120h80v200H680Zm120-600v-120H680v-80h200v200h-80ZM700-260h60v60h-60v-60Zm0-120h60v60h-60v-60Zm-60 60h60v60h-60v-60Zm-60 60h60v60h-60v-60Zm-60-60h60v60h-60v-60Zm120-120h60v60h-60v-60Zm-60 60h60v60h-60v-60Zm-60-60h60v60h-60v-60Zm240-320v240H520v-240h240ZM440-440v240H200v-240h240Zm0-320v240H200v-240h240Zm-60 500v-120H260v120h120Zm0-320v-120H260v120h120Zm320 0v-120H580v120h120Z";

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
// may be at most for the height it gets: one width rules the page (Home's
// bar, Request's card, the lists, the pads), so on a screen too short for the
// frame it narrows as a whole, Request's code with it, rather than scrolling.
// A taller screen gives the extra height to the pane. The
// card takes the frame's height less the buttons' top (20 px), the foot
// row and the gaps (55 px), and holds its code under a notch of 52 px with
// 8 px of padding each way: a frame `h` tall fits a code of `h - 125` a
// side, in a card 18 px wider.
const FRAME_HEIGHT = 524;
const widthFor = (height) => Math.min(364, Math.max(260, height - 107));

// On a touch screen, a swipe to the right does what Escape does: it presses
// the innermost close button. It counts when it is mostly sideways (80 px or more across,
// under half that up or down), quick (within 600 ms) and one finger's, and
// does not start on something that takes sideways drags itself: a text
// field, whose caret it moves, or a control that claims the touch
// (`touch-action: none`, as Slide to Confirm's knob does). A dialog over the
// screen keeps it.
function useSwipeClose(onClose) {
  const close = useRef(onClose);
  close.current = onClose;
  const start = useRef(null);
  return {
    onTouchStart: (event) => {
      start.current = null;
      if (!close.current || event.touches.length !== 1 || document.querySelector('[role="dialog"]')) return;
      for (let el = event.target; el instanceof Element; el = el.parentElement) {
        if (el.matches("input, textarea, [contenteditable]") || getComputedStyle(el).touchAction === "none") return;
      }
      const { clientX: x, clientY: y } = event.touches[0];
      start.current = { x, y, at: event.timeStamp };
    },
    onTouchEnd: (event) => {
      const from = start.current;
      start.current = null;
      if (!from || event.touches.length) return;
      const { clientX, clientY } = event.changedTouches[0];
      const across = clientX - from.x;
      if (across >= 80 && Math.abs(clientY - from.y) < across / 2 && event.timeStamp - from.at <= 600) close.current?.();
    },
    onTouchCancel: () => { start.current = null; },
  };
}

// The close button on show: the innermost one (the last in the page) that
// is enabled, visible and not under an inert parent, so a panel's own ×
// goes before the frame's.
const innermostClose = () => [...document.querySelectorAll("[data-esc-close] button:not(:disabled)")]
  .filter((el) => el.getClientRects().length > 0 && !el.closest("[inert]"))
  .at(-1);

// Escape presses the innermost close button. A modal dialog, an open
// popover and a hold in progress take Escape themselves.
function useEscapeToClose() {
  useEffect(() => {
    const onKey = (event) => {
      if (event.key !== "Escape" || event.defaultPrevented || event.isComposing || event.repeat) return;
      if (document.querySelector('[aria-modal="true"]')) return;
      const button = innermostClose();
      if (!button) return;
      event.preventDefault();
      button.click();
    };
    addEventListener("keydown", onKey);
    return () => removeEventListener("keydown", onKey);
  }, []);
}

// `back`: the screen steps back with a swipe, as with Escape (every screen
// but Home).
export function WalletFrame({ viewKey, title, top, close, back = false, foot, full = false, children }) {
  useEscapeToClose();
  // The page never scrolls: the wallet fills the screen (up to 620 px, centred
  // beyond that), and what a taller screen adds goes to the pane, not to the
  // padding above and below; the top section and the foot keep their sizes.
  // Each screen brings its own controls: Home its top row and bottom bar,
  // every other screen its title and close button in the header. A long
  // pane scrolls inside.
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
  const swipe = useSwipeClose(back ? () => innermostClose()?.click() : null);
  return (
    <main {...swipe} className="mx-auto flex h-dvh max-w-[480px] flex-col justify-center px-4 pb-[max(12px,env(safe-area-inset-bottom))] pt-[max(12px,env(safe-area-inset-top))]">
      <div ref={frame} style={{ maxWidth }} className="mx-auto flex h-full w-full max-h-[620px] min-h-0 flex-col">
        {/* Keep the old screen's layout while it fades. */}
        <AnimatePresence initial={false} mode="wait">
          <Fade key={viewKey} className="relative flex min-h-0 flex-1 flex-col">
            {(title || close) && (
              <header className="relative z-20 flex h-8 shrink-0 items-center gap-2">
                {title && <h1 className="text-xl font-bold">{title}</h1>}
                {close && (
                  <div className="ml-auto">
                    <FlatClose label={close.label} onClick={close.onClick} />
                  </div>
                )}
              </header>
            )}
            <div style={{ height: full ? 0 : 92, marginBottom: full ? 0 : "var(--wallet-frame-top-gap)" }}
              className={`wallet-frame-top relative shrink-0 ${full ? "overflow-hidden" : "overflow-x-clip"}`}>
              {top}
            </div>
            {children}
            <div style={{ height: foot ? 36 : 8 }} className="relative mt-1 shrink-0 overflow-hidden">
              {foot && <div className="absolute inset-0 flex items-center justify-between text-[12px]">{foot}</div>}
            </div>
          </Fade>
        </AnimatePresence>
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
// stays put while what it holds changes (`view`): the contacts, the settings
// pages, the backup words.
const BOX = "rounded-[12px] border border-black dark:border-white";
const Framed = createContext(false);
export const useBox = () => (useContext(Framed) ? "" : BOX);
export function BoxFrame({ view, flat = false, children }) {
  return (
    <div className={`relative flex min-h-0 flex-1 flex-col overflow-hidden ${flat ? "" : BOX}`}>
      <Framed.Provider value={true}>
        <AnimatePresence initial={false}>
          <Fade key={view} instantExit className="absolute inset-0 flex flex-col">
            {children}
          </Fade>
        </AnimatePresence>
      </Framed.Provider>
    </div>
  );
}

// A card that scrolls what it holds (the backup words) below the message.
export function ActivityLayout({ message, history }) {
  const box = useBox();
  return (
    <div className="flex min-h-0 flex-1 flex-col">
      <div className={`flex min-h-0 flex-1 flex-col overflow-hidden ${box}`}>
        {message}
        <div className="no-scrollbar min-h-0 flex-1 overflow-y-auto">{history}</div>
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
// An action as text, with its icon where it is given one.
export function TextAction({ icon, onClick, disabled, children, label, pressed }) {
  return (
    <PressDepth depth={0} onClick={onClick} disabled={disabled} aria-label={label} aria-pressed={pressed} wrapperClassName="shrink-0" className={TEXT_ACTION}>
      {icon && (
        <Swap id={icon}>
          <svg viewBox="0 -960 960 960" fill="currentColor" aria-hidden="true" className="size-[20px]"><path d={icon} /></svg>
        </Swap>
      )}
      <Swap id={String(children)}>{children}</Swap>
    </PressDepth>
  );
}


// Open the faucet's page.
function GetCoinsLink({ onClick }) {
  return (
    <PressDepth depth={0} wrapperClassName="mx-auto" onClick={onClick} className={TEXT_ACTION}>
      <svg viewBox="0 -960 960 960" fill="currentColor" aria-hidden="true" className="size-[20px]">
        <path d={COINS_ICON} />
      </svg>
      Get coins
    </PressDepth>
  );
}

// The block explorer link in the Activity heading.
export function ExplorerLink() {
  return (
    <PressDepth depth={0} onClick={() => location.assign("/explorer")} className={TEXT_ACTION}>
      <svg viewBox="0 -960 960 960" fill="currentColor" aria-hidden="true" className="size-[14px]">
        <path d={EXPLORE_ICON} />
      </svg>
      Explorer
    </PressDepth>
  );
}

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
      className="h-11! w-full rounded-xl! font-bold!"
    >
      <span className="flex items-center gap-2">
        <svg viewBox="0 -960 960 960" fill="currentColor" aria-hidden="true" className="size-[20px]">
          <path d={KEY_ICON} />
        </svg>
        Hold to backup
      </span>
    </HoldToConfirm>
  );
}

const KEY_ICON =
  "M280-400q-33 0-56.5-23.5T200-480q0-33 23.5-56.5T280-560q33 0 56.5 23.5T360-480q0 33-23.5 56.5T280-400Zm0 160q-100 0-170-70T40-480q0-100 70-170t170-70q67 0 121.5 33t86.5 87h352l120 120-180 180-80-60-80 60-85-60h-47q-32 54-86.5 87T280-240Zm0-80q56 0 98.5-34t56.5-86h125l58 41 82-61 71 55 75-75-40-40H435q-14-52-56.5-86T280-640q-66 0-113 47t-47 113q0 66 47 113t113 47Z";

export function FlatClose({ label, onClick, disabled }) {
  return (
    // Marked for Escape (`useEscapeToClose`).
    <span data-esc-close className="contents">
      <PressDepth depth={0} aria-label={label} onClick={onClick} disabled={disabled} className="h-8! w-8! border-0! px-0!">
        <svg viewBox="0 -960 960 960" fill="currentColor" aria-hidden="true" className="size-4">
          <path d={CLOSE_ICON} />
        </svg>
      </PressDepth>
    </span>
  );
}

// Which currency Home's balance leads with, kept while the page is open so
// it survives a visit to another screen; a reload starts in ₿ again.
let homeLeadsWithUsd = false;

// A tap on the figure swaps it with the line under it: ₿ over its dollar
// value, or dollars over ₿. Without a price there is nothing to swap to.
function HomeBalance({ balance, usd }) {
  const figure = useFit(48);
  const [leadsWithUsd, setLeadsWithUsd] = useState(homeLeadsWithUsd);
  const inUsd = leadsWithUsd && !!usd;
  const swap = () => {
    homeLeadsWithUsd = !inUsd;
    setLeadsWithUsd(!inUsd);
  };
  return (
    <section className="flex flex-col items-center justify-center gap-1 pb-4 pt-5">
      <button type="button" onClick={swap} disabled={!usd || balance === null}
        aria-label={inUsd ? "Show the balance in ₿" : "Show the balance in $"}
        className="flex w-full cursor-default flex-col items-center gap-1 rounded-xl outline-none focus-visible:ring-2 focus-visible:ring-black dark:focus-visible:ring-white">
      {/* Hidden only until a wallet without a cached balance first opens. */}
      {/* The ₿ and the digits are one unit, centred over the line under
          them: ValueFlash's arrow slot on the right is taken out of the
          unit's width (the arrow shows beside it for a moment). */}
      <motion.div
        initial={false}
        animate={{ opacity: balance === null ? 0 : 1 }}
        transition={IN}
        aria-hidden={balance === null}
        ref={figure}
        className="inline-flex items-center whitespace-nowrap text-[48px] leading-none"
      >
        {inUsd ? (
          <span className="font-semibold tracking-tight">{usd}</span>
        ) : (
          <>
            <span aria-hidden className="pr-[0.2em] font-semibold tracking-tight">
              ₿
            </span>
            <ValueFlash value={balance ?? 0} format={formatDigits} label="Balance in ₿" className="-mr-[calc(1em+0.375rem)] px-0! py-0! text-[1em]! leading-none! font-semibold! tracking-tight" />
          </>
        )}
      </motion.div>
      <div className="h-5 text-[14px] text-black dark:text-white">{inUsd ? formatBtc(balance ?? 0) : usd}</div>
      </button>
    </section>
  );
}

function WalletIcon({ path, className }) {
  return (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.65" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true" className={className}>
      <path d={path} />
    </svg>
  );
}

// A flat icon button in Home's top row, as `FlatClose` is in the others'.
function TopButton({ label, path, onClick }) {
  return (
    <PressDepth depth={0} aria-label={label} onClick={onClick} className="h-8! w-8! border-0! px-0!">
      <WalletIcon path={path} className="size-5" />
    </PressDepth>
  );
}

// Home, the only screen with a bottom bar. The top row (Contacts, the
// "Balance" label, Settings) and the bar (Send, the scan button,
// Request) stay put; between them one region scrolls: the balance, Get
// coins where the network has a faucet, the notice banner, then the
// Activity heading, its filter (`filter`) and the whole history
// (`activity`, or the empty state). The balance scrolls away with the list,
// and the heading and filter stay at the top once they reach it.
export function WalletHome({ balance, balanceRead, usd, onContacts, onSettings, onSend, onScan, onRequest, onGetCoins, filter, activity, banner }) {
  return (
    <div className="relative flex min-h-0 flex-1 flex-col">
      <header className="grid h-8 shrink-0 grid-cols-[2rem_1fr_2rem] items-center">
        <TopButton label="Contacts" path={CONTACTS_ICON} onClick={onContacts} />
        <h1 className="text-center text-sm font-semibold">Balance</h1>
        <TopButton label="Settings" path={SETTINGS_ICON} onClick={onSettings} />
      </header>
      <div className="no-scrollbar min-h-0 flex-1 overflow-y-auto">
        <div className="mx-auto w-full max-w-[320px]">
          <HomeBalance key={String(balanceRead)} balance={balance} usd={usd} />
        </div>
        {onGetCoins && (
          <div className="-mt-2 mb-2 flex">
            <GetCoinsLink onClick={onGetCoins} />
          </div>
        )}
        {banner}
        <section aria-label="Activity">
          <div className="sticky top-0 z-10 bg-white dark:bg-black">
            <div className="flex items-center justify-between gap-2 border-b border-black/15 py-1 dark:border-white/20">
              <h2 className="text-sm font-semibold">Activity</h2>
              <ExplorerLink />
            </div>
            {/* The history's filter (All, Sent, Received, Requests), in
                the heading's sticky block, so both stay in view as the list
                scrolls. */}
            {filter && <div className="pt-2">{filter}</div>}
          </div>
          {activity ?? <NoTransactions />}
        </section>
      </div>
      {/* Laid out as a camera's controls: the scan button, a ring around a
          disc, in the middle, and Send and Request as text either side. A
          line above and a line below run the bar's width level with the
          scan button's top and bottom; its ring in the page's colour
          breaks each where it meets the button. */}
      <nav aria-label="Wallet actions" className="relative mt-2 grid shrink-0 grid-cols-[1fr_auto_1fr] items-center">
        <div aria-hidden className="pointer-events-none absolute inset-x-0 top-1/2 h-16 -translate-y-1/2 border-y border-black/15 dark:border-white/20" />
        <PressDepth depth={0} onClick={onSend} wrapperClassName="mx-auto" className="h-11! flex-col! gap-0.5! border-0! px-4! pb-2! text-xs! font-bold!">
          <WalletIcon path="M6 18 18 6M8 6h10v10" className="size-5" />
          Send
        </PressDepth>
        <PressDepth depth={0} aria-label="Scan a QR code" onClick={onScan} wrapperClassName="relative rounded-full" className="size-16! rounded-full! border-[3px]! bg-white! p-[3px]! ring-[6px] ring-white dark:bg-black! dark:ring-black">
          <span className="flex size-full items-center justify-center rounded-full border border-black dark:border-white">
            <svg viewBox="0 -960 960 960" fill="currentColor" aria-hidden="true" className="size-6">
              <path d={SCAN_ICON} />
            </svg>
          </span>
        </PressDepth>
        <PressDepth depth={0} onClick={onRequest} wrapperClassName="mx-auto" className="h-11! flex-col! gap-0.5! border-0! px-4! pb-2! text-xs! font-bold!">
          <WalletIcon path="M18 6 6 18m0-10v10h10" className="size-5" />
          Request
        </PressDepth>
      </nav>
    </div>
  );
}

export function NewWalletShell({ balance }) {
  return (
    <WalletFrame viewKey="home" full>
      <WalletHome balance={balance} />
    </WalletFrame>
  );
}
