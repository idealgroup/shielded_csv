// The wallet frame and Home, shared by the app and the prerender.

import { createContext, useCallback, useContext, useEffect, useLayoutEffect, useRef, useState } from "react";
import { AnimatePresence, motion } from "motion/react";
import { HoldToConfirm } from "./components/interior/hold-to-confirm";
import { PressDepth } from "./components/interior/press-depth";
import { ValueFlash } from "./components/interior/value-flash";
import { Fade, IN, SPRING, Swap } from "./motion.jsx";

export const TABS = [
  { value: "home", label: "Home", icon: "m3 10 9-7 9 7v10a1 1 0 0 1-1 1h-5v-7H9v7H4a1 1 0 0 1-1-1Z" },
  { value: "activity", label: "Activity", icon: "M3 12h4l3-7 4 14 3-7h4" },
  { value: "contacts", label: "Contacts", icon: "M16 21v-2a4 4 0 0 0-4-4H6a4 4 0 0 0-4 4v2m20 0v-2a4 4 0 0 0-3-4m-3-12a4 4 0 0 1 0 8M13 7a4 4 0 1 1-8 0 4 4 0 0 1 8 0Z" },
  { value: "settings", label: "Settings", icon: "M10 2h4l.5 2.8 1.5.7 2.4-1.6 1.7 1.7L18.5 8l.7 1.5 2.8.5v4l-2.8.5-.7 1.5 1.6 2.4-1.7 1.7-2.4-1.6-1.5.7-.5 2.8h-4l-.5-2.8-1.5-.7-2.4 1.6-1.7-1.7L5.5 16l-.7-1.5L2 14v-4l2.8-.5.7-1.5L3.9 5.6l1.7-1.7L8 5.5l1.5-.7L10 2ZM15 12a3 3 0 1 1-6 0 3 3 0 0 1 6 0Z" },
  { value: "request", label: "Request" },
  { value: "send", label: "Send" },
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
// card takes the frame's height less the buttons' top (20 px), the foot
// row, the tab bar and the gaps (108 px), and holds its code under a notch
// of 52 px with 8 px of padding each way: a frame `h` tall fits a code of
// `h - 178` a side, in a card 18 px wider.
const FRAME_HEIGHT = 524;
const widthFor = (height) => Math.min(364, Math.max(260, height - 160));

// The close button on show: the innermost one (the last in the page) that
// is enabled, visible and not under an inert parent, so a panel's own ×
// goes before the frame's.
const innermostClose = () => [...document.querySelectorAll("[data-esc-close] button:not(:disabled)")]
  .filter((el) => el.getClientRects().length > 0 && !el.closest("[inert]"))
  .at(-1);

// Escape presses the innermost close button. A modal dialog, an open
// popover and a hold in progress take Escape themselves. The browser's
// back does the same (screen-history.js).
// `otherwise`: what Escape does with no close button on show (nothing, without it).
export function useEscapeToClose(otherwise) {
  const fallback = useRef(otherwise);
  fallback.current = otherwise;
  useEffect(() => {
    const onKey = (event) => {
      if (event.key !== "Escape" || event.defaultPrevented || event.isComposing || event.repeat) return;
      if (document.querySelector('[aria-modal="true"]')) return;
      const button = innermostClose();
      if (!button && !fallback.current) return;
      event.preventDefault();
      if (button) button.click();
      else fallback.current();
    };
    addEventListener("keydown", onKey);
    return () => removeEventListener("keydown", onKey);
  }, []);
}

// Fit marked editing panes above the phone keyboard. Relayouts happen on
// the frame; revealing a focused field only scrolls its own list.
function useWalletKeyboardViewport(frameRef) {
  useLayoutEffect(() => {
    const frame = frameRef.current;
    const doc = frame.ownerDocument;
    const viewport = doc.defaultView.visualViewport;
    if (!viewport) return;

    const coarse = doc.defaultView.matchMedia("(pointer: coarse)").matches;
    let restingHeight = viewport.height;
    let request = 0;
    const clear = () => {
      delete frame.dataset.walletKeyboard;
      frame.style.removeProperty("--wallet-viewport-top");
      frame.style.removeProperty("--wallet-viewport-height");
    };
    const resize = () => {
      request = 0;
      const field = doc.activeElement;
      const pane = field?.closest("[data-wallet-keyboard-pane]");
      const typing = frame.contains(pane) && field.matches("input:not([readonly]), textarea:not([readonly])");
      if (!typing) restingHeight = viewport.height;
      const layoutHeight = Math.max(doc.documentElement.clientHeight, coarse ? restingHeight : 0);
      if (!typing || viewport.scale !== 1 || viewport.height + 80 >= layoutHeight) {
        clear();
        return;
      }
      frame.dataset.walletKeyboard = "";
      frame.style.setProperty("--wallet-viewport-top", `${viewport.offsetTop}px`);
      frame.style.setProperty("--wallet-viewport-height", `${viewport.height}px`);

      const list = field.closest("[data-wallet-keyboard-list]");
      if (!list) return;
      const bounds = list.getBoundingClientRect();
      const row = field.closest("li")?.getBoundingClientRect();
      const target = row && row.height <= bounds.height ? row : field.getBoundingClientRect();
      if (target.bottom > bounds.bottom) list.scrollTop += target.bottom - bounds.bottom;
      else if (target.top < bounds.top) list.scrollTop -= bounds.top - target.top;
    };
    const schedule = () => { if (!request) request = requestAnimationFrame(resize); };
    frame.addEventListener("focusin", schedule);
    frame.addEventListener("focusout", schedule);
    viewport.addEventListener("resize", schedule);
    viewport.addEventListener("scroll", schedule);
    return () => {
      frame.removeEventListener("focusin", schedule);
      frame.removeEventListener("focusout", schedule);
      viewport.removeEventListener("resize", schedule);
      viewport.removeEventListener("scroll", schedule);
      cancelAnimationFrame(request);
      clear();
    };
  }, [frameRef]);
}

// `home`: what a step back (Escape, the browser's back) does on a
// tab other than Home with no close button on show: Activity's filter goes
// back to All, and from there, as from Contacts and Settings, Home opens.
// `notice`: a status the whole wallet shows (the wallet busy in another
// tab), in the flow just above the tab bar, where it takes room from the
// pane rather than covering a control. `badges`: a count on a tab's icon,
// by tab (Activity's, what waits on this wallet), none at zero.
export function WalletFrame({ tab, viewKey = tab, onSelect, title, top, close, home, foot, full = false, notice = null, badges = {}, children }) {
  useEscapeToClose(home);
  const onTab = TABS.some((t) => t.icon && t.value === tab);
  const walletFrame = useRef(null);
  useWalletKeyboardViewport(walletFrame);
  // Extra height goes to the pane, which scrolls independently. The tab
  // bar stays at the bottom of the viewport above the safe area.
  // The full frame's width until it is measured, as the prerendered page has it.
  const [maxWidth, setMaxWidth] = useState(widthFor(FRAME_HEIGHT));
  const frame = useCallback((el) => {
    if (!el) return;
    const fit = () => {
      if (!el.closest("[data-wallet-keyboard]")) setMaxWidth(widthFor(el.getBoundingClientRect().height));
    };
    fit();
    const watch = new ResizeObserver(fit);
    watch.observe(el);
    return () => watch.disconnect();
  }, []);
  return (
    <main ref={walletFrame} className="mx-auto flex h-dvh max-w-[480px] flex-col px-4 pb-[max(12px,env(safe-area-inset-bottom))] pt-[max(12px,env(safe-area-inset-top))]">
      <div ref={frame} style={{ maxWidth }} className="mx-auto flex h-full w-full min-h-0 flex-col">
        {/* The old screen goes at once and the new one fades in: while a
            long wallet call keeps the page busy, a screen that waited for
            the old one's fade to finish showed only seconds after its tab
            was tapped, and one that faded in under it overlapped it. The
            bottom navigation stays available during the transition. */}
        <AnimatePresence initial={false} mode="popLayout">
          <Fade instantExit key={viewKey} className="relative flex min-h-0 flex-1 flex-col">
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
        {notice}
        {/* Screens outside the tabs (Send, Request) close back to one, so the bar folds away. */}
        <motion.div
          initial={false}
          animate={{ height: onTab ? "auto" : 0, opacity: onTab ? 1 : 0 }}
          transition={SPRING}
          inert={!onTab}
          className="shrink-0 overflow-hidden"
        >
          <nav aria-label="Wallet" className="grid grid-cols-4 border-t border-black/15 pt-1 dark:border-white/20">
            {TABS.filter((item) => item.icon).map(({ value, label, icon }) => {
              const count = badges[value] > 0 ? badges[value] : 0;
              return (
                <button
                  key={value}
                  type="button"
                  aria-current={tab === value ? "page" : undefined}
                  aria-label={count ? `${label}, ${count} waiting on you` : undefined}
                  onClick={() => onSelect(value)}
                  className="flex min-h-12 flex-col items-center justify-center gap-1 rounded-md text-xs font-medium opacity-65 hover:opacity-100 focus-visible:outline-2 focus-visible:-outline-offset-2 aria-[current=page]:font-bold aria-[current=page]:opacity-100"
                >
                  <span className="relative">
                    <WalletIcon path={icon} className="size-5" />
                    {count > 0 && (
                      <span data-badge="" aria-hidden="true" className="absolute -right-2.5 -top-1.5 grid h-4 min-w-4 place-items-center rounded-full border border-white bg-black px-1 text-[10px] font-bold leading-none text-white tabular-nums dark:border-black dark:bg-white dark:text-black">
                        {count > 99 ? "99+" : count}
                      </span>
                    )}
                  </span>
                  {label}
                </button>
              );
            })}
          </nav>
        </motion.div>
      </div>
    </main>
  );
}

// A ref for an inline box on one line that keeps it at `max` pixels or
// smaller, as wide as `bound(el)` (its parent by default) allows, less
// `inset` pixels: a large amount shrinks rather than wrapping or being cut
// off. `inset` may be a function of the box, read at each fit, for room
// that what sits beside it takes (`Balance`'s fiat value on its row); the
// box's siblings are then watched too. It fits again when its content or
// the space for it changes size.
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
      const room = box.clientWidth - parseFloat(paddingLeft) - parseFloat(paddingRight) - (typeof inset === "function" ? inset(el) : inset);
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
    if (typeof inset === "function") for (const other of box.children) if (other !== el) watch.observe(other);
    stop.current = () => {
      cancelAnimationFrame(frame);
      watch.disconnect();
    };
  }, [max]);
}

// How far the frame's header gives way to a pane under it, largest first:
// not at all (92px, or 42px at 600px tall and under), two lines in 42px,
// one 24px line, and no header. styles.css sizes each (`data-top-yield`).
const TOP_YIELDS = [null, "short", "line", "none"];

// While `active`, the header above `pane` (a ref to a review, which may
// scroll itself) takes the largest of those sizes that leaves nothing in
// the pane cut off: its notes (`.send-review-notes`, which scroll on their
// own once the pad is at its floor) and its foot (the pane scrolls once its
// rows outgrow it). Measured, not set by the screen's height, since what
// the notes hold (a fee line wrapping, a privacy note, a long description)
// varies; tried again after every render and when the frame or the pane
// changes size. The pane is watched itself since something else in the
// frame can take its room while the frame keeps its size (the wallet-busy
// notice opening over the tab bar). Where nothing fits, there is no header,
// as without one.
export function useYieldingTop(pane, active) {
  const fit = useCallback(() => {
    const el = pane.current;
    const frame = el?.closest("main");
    if (!frame?.querySelector(".wallet-frame-top")) return;
    const notes = el.querySelector(".send-review-notes");
    const cut = (box) => !!box && box.scrollHeight > box.clientHeight;
    for (const level of TOP_YIELDS) {
      if (level) frame.dataset.topYield = level;
      else delete frame.dataset.topYield;
      if (!cut(el) && !cut(notes)) return;
    }
  }, [pane]);
  // The observer and the pane it watches, which a review's key can replace.
  const watching = useRef(null);
  useLayoutEffect(() => {
    const frame = active && pane.current?.closest("main");
    if (!frame) return;
    // On the next frame: the size picked resizes the pane being watched,
    // which settles once a fit finds the same size again.
    let next = 0;
    const watch = new ResizeObserver(() => {
      cancelAnimationFrame(next);
      next = requestAnimationFrame(fit);
    });
    watch.observe(frame);
    watching.current = { watch, el: null };
    return () => {
      cancelAnimationFrame(next);
      watch.disconnect();
      watching.current = null;
      delete frame.dataset.topYield;
    };
  }, [active, fit, pane]);
  useLayoutEffect(() => {
    if (!active) return;
    fit();
    const now = watching.current;
    if (now && now.el !== pane.current) {
      if (now.el) now.watch.unobserve(now.el);
      now.el = pane.current;
      if (now.el) now.watch.observe(now.el);
    }
  });
}

// Where a short screen lays the balance out in a row (styles.css), the
// fiat value after the figure shares its line, so the figure fits to the
// width less the fiat value and the gap; a third line (`sub`) wraps under
// both. Stacked, the figure has the width to itself. A pixel spare keeps a
// fractional width from wrapping the fiat value.
function besideFigure(el) {
  const row = getComputedStyle(el.parentElement);
  const beside = el.nextElementSibling;
  if (!row.flexDirection.startsWith("row") || !beside) return 0;
  return beside.getBoundingClientRect().width + (parseFloat(row.columnGap) || 0) + 1;
}

// `text` takes the figure's place (Send's review typed in dollars); `label`
// names the figure. ValueFlash says the ₿ digits to screen readers as they
// settle; `text` is said as an `<output>` named by `label`, a live status
// too, so a dollar amount being typed is heard as the ₿ one is. `sub` is a
// muted third line under the fiat value (Send's review: the balance under
// the amount to send). `arrow` false keeps ValueFlash's arrow off, for a
// figure being typed. `ref` takes the whole balance, for a pad to shake it
// when a key is refused (Send's gift link, whose amount is this header).
export function Balance({ ref, balance, usd, text, label = "Balance in ₿", sub = null, arrow = true }) {
  const figure = useFit(44, undefined, besideFigure);
  return (
    <section ref={ref} className="wallet-balance flex h-full w-full flex-col items-center justify-center gap-1">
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
          <output aria-label={label} className="font-semibold tracking-tight">{text}</output>
        ) : (
          <>
            <span aria-hidden className="pr-[0.2em] font-semibold tracking-tight">
              ₿
            </span>
            <ValueFlash value={balance ?? 0} format={formatDigits} label={label} trailing={arrow ? undefined : false} className="-mr-[calc(1em+0.375rem)] px-0! py-0! text-[1em]! leading-none! font-semibold! tracking-tight" />
          </>
        )}
      </motion.div>
      <div className="h-5 text-[14px] text-black dark:text-white">{usd}</div>
      {sub && <div className="wallet-balance-sub text-center text-[12px] leading-none text-black opacity-60 dark:text-white">{sub}</div>}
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

// The Activity pane scrolls its rows below its filter row and the message,
// which stay put.
export function ActivityLayout({ filter, message, history }) {
  const box = useBox();
  return (
    <div className="flex min-h-0 flex-1 flex-col">
      <div className={`flex min-h-0 flex-1 flex-col overflow-hidden ${box}`}>
        {filter}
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

// `escape`: whether Escape (and so the browser's back) presses
// it; not for a × that removes something rather than stepping back.
export function FlatClose({ label, onClick, disabled, escape = true }) {
  return (
    // Marked for Escape (`useEscapeToClose`).
    <span data-esc-close={escape ? "" : undefined} className="contents">
      <PressDepth depth={0} aria-label={label} onClick={onClick} disabled={disabled} className="h-8! w-8! border-0! px-0!">
        <svg viewBox="0 -960 960 960" fill="currentColor" aria-hidden="true" className="size-4">
          <path d={CLOSE_ICON} />
        </svg>
      </PressDepth>
    </span>
  );
}

// Which currency Home's balance leads with, kept while the page is open so
// it survives a change of tab; a reload starts in ₿ again.
let homeLeadsWithUsd = false;

// A tap on the figure swaps it with the line under it: ₿ over its dollar
// value, or dollars over ₿. Without a price there is nothing to swap to.
function HomeBalance({ balance, usd }) {
  const figure = useFit(56);
  const [leadsWithUsd, setLeadsWithUsd] = useState(homeLeadsWithUsd);
  const inUsd = leadsWithUsd && !!usd;
  const swap = () => {
    homeLeadsWithUsd = !inUsd;
    setLeadsWithUsd(!inUsd);
  };
  return (
    <section className="flex flex-col items-center justify-center gap-1 py-4">
      <h1 className="mb-4 text-sm font-semibold">Balance</h1>
      <button type="button" onClick={swap} disabled={!usd || balance === null}
        aria-label={inUsd ? "Show the balance in ₿" : "Show the balance in $"}
        className="flex max-w-full cursor-pointer flex-col items-center gap-1 rounded-xl outline-none focus-visible:ring-2 focus-visible:ring-black disabled:cursor-default dark:focus-visible:ring-white">
      {/* Hidden only until a wallet without a cached balance first opens. */}
      {/* Match the arrow slot on the right to center the digits. */}
      <motion.div
        initial={false}
        animate={{ opacity: balance === null ? 0 : 1 }}
        transition={IN}
        aria-hidden={balance === null}
        ref={figure}
        className="inline-flex items-center whitespace-nowrap text-[56px] leading-none"
      >
        {inUsd ? (
          <span className="font-semibold tracking-tight">{usd}</span>
        ) : (
          <>
            <span aria-hidden className="w-[calc(1em+0.375rem)] pr-[0.2em] text-right font-semibold tracking-tight">
              ₿
            </span>
            <ValueFlash value={balance ?? 0} format={formatDigits} label="Balance in ₿" className="px-0! py-0! text-[1em]! leading-none! font-semibold! tracking-tight" />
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

export function WalletHome({ balance, balanceRead, usd, onSend, onReceive, onGetCoins, onActivity, activity, banner, children }) {
  return (
    <div className="flex min-h-0 flex-1 flex-col">
      <div className="mx-auto w-full max-w-[320px] shrink-0">
        <HomeBalance key={String(balanceRead)} balance={balance} usd={usd} />
        <div className="grid grid-cols-2 gap-3 p-px">
          <PressDepth depth={0} onClick={onSend} className="h-12! w-full rounded-xl! bg-black! text-sm! font-bold! text-white! dark:bg-white! dark:text-black!">
            <WalletIcon path="M6 18 18 6M8 6h10v10" className="size-5" />
            Send
          </PressDepth>
          <PressDepth depth={0} onClick={onReceive} className="h-12! w-full rounded-xl! text-sm! font-bold!">
            <WalletIcon path="M18 6 6 18m0-10v10h10" className="size-5" />
            Request
          </PressDepth>
        </div>
        {onGetCoins && (
          <div className="mt-2 flex">
            <GetCoinsLink onClick={onGetCoins} />
          </div>
        )}
      </div>
      <div className="no-scrollbar mt-4 min-h-0 flex-1 overflow-y-auto">
        {banner}
        <section aria-label="Recent activity" className="mb-3 border-t border-black/15 pt-2 dark:border-white/20">
          <div className="flex items-center justify-between gap-2">
            <h2 className="text-sm font-semibold">Recent activity</h2>
            <PressDepth depth={0} onClick={onActivity} className={TEXT_ACTION}>
              View activity
            </PressDepth>
          </div>
          {activity ?? <p className="py-3 text-[13px] opacity-70">No activity yet</p>}
        </section>
        {children}
      </div>
    </div>
  );
}

export function NewWalletShell({ balance }) {
  return (
    <WalletFrame tab="home" full onSelect={() => {}}>
      <WalletHome balance={balance} />
    </WalletFrame>
  );
}
