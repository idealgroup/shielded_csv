// The wallet screen's frame: each screen's top section, its pane, and on
// Activity, home, the dock. index.html also carries it prerendered with a new wallet's Activity
// (build.mjs), so Create on a first visit shows the wallet at once, before
// any script has run.

import { createContext, useCallback, useContext, useRef, useState } from "react";
import { AnimatePresence, motion } from "motion/react";
import { HoldToConfirm } from "./components/interior/hold-to-confirm";
import { PressDepth } from "./components/interior/press-depth";
import { ValueFlash } from "./components/interior/value-flash";
import { Fade, IN, SPRING, Slide, Swap } from "./motion.jsx";

export const TABS = [
  { value: "activity", label: "Activity" },
  { value: "request", label: "Receive" },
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
// may be at most for the height it gets: one width rules the page (the dock,
// Request's card, the lists, the pads), so on a screen too short for the
// frame it narrows as a whole, Request's code with it, rather than scrolling.
// A taller screen gives the extra height to the pane. The card takes the
// frame's height less the header, the top section, the foot row and the
// gaps, and holds its code under a notch of 52 px with 8 px of padding each
// way.
const FRAME_HEIGHT = 576;
const widthFor = (height) => Math.min(364, Math.max(260, height - 212));

// The wallet's screens. Activity is home: a header with Contacts and
// Settings at its ends (`corners`), the balance under it, the history, and
// at the bottom, where the thumb is, the dock: Receive, Scan and Send.
// Request (Receive) and Send each open over it, their header holding Close,
// which goes home, and the screen's name; `onSelect` takes the tab to show,
// `onScan` opens Send's scanner.
export function WalletFrame({ tab, dir = 1, onSelect, onScan, top, corners, foot, children }) {
  // The page never scrolls: the wallet fills the screen (up to 860 px, centred
  // beyond that), and what a taller screen adds goes to the pane, not to the
  // padding above and below; the header, the top section, the foot and the
  // dock keep their sizes. A pane scrolls inside if it must.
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
  const home = tab === "activity";
  const title = TABS.find((t) => t.value === tab)?.label;
  return (
    <main className="mx-auto flex h-dvh max-w-[480px] flex-col justify-center px-4 pb-[max(12px,env(safe-area-inset-bottom))] pt-[max(8px,env(safe-area-inset-top))]">
      <div ref={frame} style={{ maxWidth }} className="mx-auto flex h-full w-full max-h-[860px] min-h-0 flex-col">
        {/* The header: home's Contacts and Settings at its ends, or the
            screen's name with Close at its right end; a step's Back takes its
            left end (`HEADER_BACK`, from the top section). Each fades into the
            other. */}
        <header className="relative h-11 shrink-0">
          <AnimatePresence initial={false}>
            {home ? (
              corners && (
                <Fade key="corners" className="absolute inset-0 flex items-center justify-between">
                  {corners}
                </Fade>
              )
            ) : (
              <Fade key="close" className="absolute inset-0 grid grid-cols-[72px_1fr_72px] items-center">
                <h1 className="col-start-2 truncate text-center text-[17px] font-semibold tracking-tight">{title}</h1>
                <span className="flex justify-end">
                  <RoundAction icon={CLOSE_ICON} label="Close" onClick={() => onSelect("activity")} />
                </span>
              </Fade>
            )}
          </AnimatePresence>
        </header>
        {/* Clipped at the sides only, where the top sections slide in and out:
            a digit rolling above or below the line must not be cut. */}
        <div className="relative h-[100px] shrink-0 overflow-x-clip">{top}</div>
        <div className="h-2 shrink-0" />
        {children}
        {/* A screen without links gives their row to its pane. */}
        <motion.div initial={false} animate={{ height: foot ? 36 : 4 }} transition={SPRING} className="relative mt-1 shrink-0 overflow-hidden">
          <AnimatePresence initial={false} custom={dir}>
            {foot && (
              <Slide key={tab} dir={dir} className="absolute inset-0 flex items-center justify-between text-[12px]">
                {foot}
              </Slide>
            )}
          </AnimatePresence>
        </motion.div>
        {/* Home's dock; Receive and Send give its room to their panes. */}
        <motion.div initial={false} animate={{ height: home ? 64 : 0, opacity: home ? 1 : 0 }} transition={SPRING} className="shrink-0 overflow-hidden">
          <Dock onSelect={onSelect} onScan={onScan} disabled={!home} />
        </motion.div>
      </div>
    </main>
  );
}

// Where a step's Back goes, set in its top section: the header's left end,
// over the header (the top section follows it), which leaves that end free.
export const HEADER_BACK = "absolute left-0 -top-11 z-10 flex h-11 items-center";

// A round icon button: the ends of the header.
export function RoundAction({ icon, label, onClick, pressed }) {
  return (
    <PressDepth depth={0} onClick={onClick} aria-label={label} aria-pressed={pressed} wrapperClassName="shrink-0 rounded-full" className="size-10! rounded-full! bg-surface! px-0!">
      <Swap id={icon}>
        <svg viewBox="0 -960 960 960" fill="currentColor" aria-hidden="true" className="size-[20px]"><path d={icon} /></svg>
      </Swap>
    </PressDepth>
  );
}

// Receive, Scan and Send: the three ways money moves, under the thumb. Send
// leads, in the accent; Scan opens Send's scanner.
function Dock({ onSelect, onScan, disabled }) {
  const pill = "h-14! w-full gap-2! rounded-full! text-[16px]! font-semibold!";
  return (
    <nav aria-label="Wallet" inert={disabled || undefined} className="flex items-center gap-2 pt-2">
      <PressDepth depth={0} onClick={() => onSelect("request")} wrapperClassName="min-w-0 flex-1 rounded-full" className={`${pill} bg-surface!`}>
        <Icon path={RECEIVE_ICON} />
        Receive
      </PressDepth>
      <PressDepth depth={0} onClick={onScan} aria-label="Scan" wrapperClassName="shrink-0 rounded-full" className="size-14! rounded-full! bg-surface! px-0!">
        <Icon path={SCAN_ICON} className="size-[22px]" />
      </PressDepth>
      <PressDepth depth={0} onClick={() => onSelect("send")} wrapperClassName="min-w-0 flex-1 rounded-full" className={`${pill} bg-accent! text-on-accent!`}>
        <Icon path={SEND_UP_ICON} />
        Send
      </PressDepth>
    </nav>
  );
}

function Icon({ path, className = "size-[20px]" }) {
  return (
    <svg viewBox="0 -960 960 960" fill="currentColor" aria-hidden="true" className={className}>
      <path d={path} />
    </svg>
  );
}

const RECEIVE_ICON = "M440-800v487L216-537l-56 57 320 320 320-320-56-57-224 224v-487h-80Z";
const SEND_UP_ICON = "M440-160v-487L216-423l-56-57 320-320 320 320-56 57-224-224v487h-80Z";
export const SCAN_ICON =
  "M80-680v-200h200v80H160v120H80Zm0 600v-200h80v120h120v80H80Zm600 0v-80h120v-120h80v200H680Zm120-600v-120H680v-80h200v200h-80ZM700-260h60v60h-60v-60Zm0-120h60v60h-60v-60Zm-60 60h60v60h-60v-60Zm-60 60h60v60h-60v-60Zm-60-60h60v60h-60v-60Zm120-120h60v60h-60v-60Zm-60 60h60v60h-60v-60Zm-60-60h60v60h-60v-60Zm240-320v240H520v-240h240ZM440-440v240H200v-240h240Zm0-320v240H200v-240h240Zm-60 500v-120H260v120h120Zm0-320v-120H260v120h120Zm320 0v-120H580v120h120Z";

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

// `text` takes the figure's place (Request's "Any amount"); `label` names the
// digits. With `onToggle` (home's balance) a tap hides the figures, blurred
// past reading, and shows them again (`hidden`), as the Bitcoin Design Guide
// suggests for a balance others may see over a shoulder.
export function Balance({ balance, usd, text, label = "Balance in ₿", hidden = false, onToggle }) {
  // Fitted to the section's width: the button around it, when there is
  // one, is only as wide as what it holds (less its padding).
  const figure = useFit(52, (el) => el.closest("section"), onToggle ? 40 : 0);
  const veil = `transition-[filter] duration-200 ${hidden ? "blur-[14px]" : ""}`;
  const figures = (
    <>
      {/* Hidden only until a wallet without a cached balance first opens. */}
      {/* The ₿ and the digits are one unit, centred over the fiat value:
          ValueFlash's arrow slot on the right is taken out of the unit's
          width (the arrow shows beside it for a moment). */}
      <motion.div
        initial={false}
        animate={{ opacity: balance === null ? 0 : 1 }}
        transition={IN}
        aria-hidden={balance === null || hidden}
        ref={figure}
        className={`inline-flex items-center whitespace-nowrap text-[52px] leading-none ${veil}`}
      >
        {text ? (
          <span className="text-[0.8em] font-semibold tracking-tight">{text}</span>
        ) : (
          <>
            <span aria-hidden className="pr-[0.16em] text-[0.56em] font-medium text-muted">
              ₿
            </span>
            <ValueFlash value={balance ?? 0} format={formatDigits} label={label} className="-mr-[calc(1em+0.375rem)] px-0! py-0! text-[1em]! leading-none! font-bold! tracking-[-0.03em]" />
          </>
        )}
      </motion.div>
      <div aria-hidden={hidden || undefined} className={`h-5 text-[15px] font-medium text-muted tabular-nums ${veil}`}>{usd}</div>
    </>
  );
  if (onToggle)
    return (
      <section className="flex h-full w-full flex-col items-center justify-center pb-3">
        <button
          type="button"
          onClick={onToggle}
          aria-pressed={hidden}
          className="flex select-none flex-col items-center gap-1.5 rounded-2xl px-5 py-1 outline-none focus-visible:ring-2 focus-visible:ring-accent"
          style={{ touchAction: "manipulation", WebkitTapHighlightColor: "transparent" }}
        >
          {figures}
          <span className="sr-only">{hidden ? "Balance hidden. Show balance" : "Hide balance"}</span>
        </button>
      </section>
    );
  return (
    <section className="flex h-full w-full flex-col items-center justify-center gap-1.5 pb-3">
      {figures}
    </section>
  );
}

// A card's frame. Inside a `BoxFrame` the card leaves it to the frame, which
// stays put while what it holds changes (`view`): the history, the contacts,
// the settings pages. `bare`: no card, the content on the page itself, as
// home's history is, so a short list ends where its rows do.
const BOX = "card rounded-[18px] bg-surface";
const Framed = createContext(false);
export const useBox = () => (useContext(Framed) ? "" : BOX);
export function BoxFrame({ view, bare = false, children }) {
  return (
    <div className={`relative flex min-h-0 flex-1 flex-col overflow-hidden rounded-[18px] transition-colors duration-200 ${bare ? "" : "card bg-surface"}`}>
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

// The Activity pane's layout: its heading (Activity, with `foot`, Get coins
// where the network has a faucet, at its right) and under it the history
// on a card, `message` above its rows, which scroll inside (no scrollbar).
export function ActivityLayout({ message, history, foot }) {
  return (
    <div className="flex min-h-0 flex-1 flex-col">
      <div className="flex h-12 shrink-0 items-center justify-between pl-1">
        <h2 className="text-[20px] font-bold tracking-tight">Activity</h2>
        {foot}
      </div>
      {/* An inset grouped list, as iOS has it: a card as tall as its rows,
          which scroll inside it once they fill the room. */}
      <div className="card flex min-h-0 shrink flex-col overflow-hidden rounded-[20px] bg-surface">
        {message}
        <div className="no-scrollbar min-h-0 flex-auto overflow-y-auto">{history}</div>
      </div>
    </div>
  );
}

// An empty list: its icon in a round chip, one line and, if there is
// something to do, an action; centred in what room the list has.
export function EmptyState({ icon, children, action }) {
  return (
    <div className="flex min-h-full flex-1 flex-col items-center justify-center gap-3 px-8 pb-6 pt-8 text-center">
      <span className="flex size-14 items-center justify-center rounded-full bg-surface">
        <svg viewBox="0 -960 960 960" fill="currentColor" aria-hidden="true" className="size-6">
          <path d={icon} />
        </svg>
      </span>
      <p className="max-w-[260px] text-[14px] leading-snug text-muted">{children}</p>
      {action}
    </div>
  );
}

// A drop, for the faucet.
export const COINS_ICON = "M480-80q-133 0-226.5-92T160-400q0-62 26-117t71-104l223-219 223 219q45 49 71 104t26 117q0 136-93.5 228T480-80Z";

export const HISTORY_ICON =
  "M480-120q-138 0-240.5-91.5T122-440h82q14 104 92.5 172T480-200q117 0 198.5-81.5T760-480q0-117-81.5-198.5T480-760q-69 0-129 32t-101 88h110v80H120v-240h80v94q51-64 124.5-99T480-840q75 0 140.5 28.5t114 77q48.5 48.5 77 114T840-480q0 75-28.5 140.5t-77 114q-48.5 48.5-114 77T480-120Zm112-192L440-464v-216h80v184l128 128-56 56Z";

export function NoTransactions() {
  return (
    <EmptyState icon={HISTORY_ICON}>
      <span className="block text-[15px] font-semibold text-ink">No transactions yet</span>
      What you send and receive shows here.
    </EmptyState>
  );
}

// A PressDepth without its border or depth, so an action reads as text and
// still gives under the finger.
export const TEXT_ACTION = "h-8! gap-1.5! border-0! px-1.5! text-[14px]! font-medium!";

export const PERSON_ICON = "M480-480q-66 0-113-47t-47-113q0-66 47-113t113-47q66 0 113 47t47 113q0 66-47 113t-113 47ZM160-160v-112q0-34 17.5-62.5T224-378q62-31 126-46.5T480-440q66 0 130 15.5T736-378q29 15 46.5 43.5T800-272v112H160Zm80-80h480v-32q0-11-5.5-20T700-306q-54-27-109-40.5T480-360q-56 0-111 13.5T260-306q-9 5-14.5 14t-5.5 20v32Zm240-320q33 0 56.5-23.5T560-640q0-33-23.5-56.5T480-720q-33 0-56.5 23.5T400-640q0 33 23.5 56.5T480-560Zm0-80Zm0 400Z";
export const CLOSE_ICON = "m256-200-56-56 224-224-224-224 56-56 224 224 224-224 56 56-224 224 224 224-56 56-224-224-224 224Z";
export const SETTINGS_ICON =
  "m370-80-16-128q-13-5-24.5-12T307-235l-119 50L78-375l103-78q-1-7-1-13.5v-27q0-6.5 1-13.5L78-585l110-190 119 50q11-8 23-15t24-12l16-128h220l16 128q13 5 24.5 12t22.5 15l119-50 110 190-103 78q1 7 1 13.5v27q0 6.5-2 13.5l103 78-110 190-118-50q-11 8-23 15t-24 12L590-80H370Zm70-80h79l14-106q31-8 57.5-23.5T639-327l99 41 39-68-86-65q5-14 7-29.5t2-31.5q0-16-2-31.5t-7-29.5l86-65-39-68-99 42q-22-23-48.5-38.5T533-694l-13-106h-79l-14 106q-31 8-57.5 23.5T321-633l-99-41-39 68 86 64q-5 15-7 30t-2 32q0 16 2 31t7 30l-86 65 39 68 99-42q22 23 48.5 38.5T427-266l13 106Zm42-180q58 0 99-41t41-99q0-58-41-99t-99-41q-59 0-99.5 41T342-480q0 58 40.5 99t99.5 41Zm-2-140Z";

// An action as text with its icon.
export function TextAction({ icon, onClick, disabled, children, label, pressed }) {
  return (
    <PressDepth depth={0} onClick={onClick} disabled={disabled} aria-label={label} aria-pressed={pressed} wrapperClassName="shrink-0" className={TEXT_ACTION}>
      <Swap id={icon}>
        <svg viewBox="0 -960 960 960" fill="currentColor" aria-hidden="true" className="size-[20px]"><path d={icon} /></svg>
      </Swap>
      <Swap id={String(children)}>{children}</Swap>
    </PressDepth>
  );
}

// Contacts and Settings: on Activity, home, the round buttons in its top
// corners (`round`); on Request, Contacts alone as a text action in the foot
// (no `onSettings`: the settings are home's). Contacts at the left (`back`,
// an icon and a label, once the contacts show, to go back to what was
// there) and Settings at the right (Close while they show). They say by
// their icon and label what a tap does.
export function PeopleToggles({ contacts, back, settingsOn, onContacts, onSettings, round = false }) {
  if (round)
    return (
      <>
        <RoundAction icon={contacts ? back.icon : PERSON_ICON} label={contacts ? back.aria : "Contacts"} pressed={contacts} onClick={onContacts} />
        <RoundAction icon={settingsOn ? CLOSE_ICON : SETTINGS_ICON} label={settingsOn ? "Close settings" : "Request settings"} pressed={settingsOn} onClick={onSettings} />
      </>
    );
  return (
    <>
      <span className="flex min-w-0 flex-1 justify-start">
        <TextAction icon={contacts ? back.icon : PERSON_ICON} label={contacts ? back.aria : "Contacts"} pressed={contacts} onClick={onContacts}>
          {contacts ? back.label : "Contacts"}
        </TextAction>
      </span>
      {onSettings && (
        <span className="flex min-w-0 flex-1 justify-end">
          <TextAction icon={settingsOn ? CLOSE_ICON : SETTINGS_ICON} label={settingsOn ? "Close settings" : "Request settings"} pressed={settingsOn} onClick={onSettings}>
            {settingsOn ? "Close" : "Settings"}
          </TextAction>
        </span>
      )}
    </>
  );
}


// What the history's heading holds at its right: `more`, Get coins where the
// network has a faucet. Backing up is in the settings, and a Bitcoin address
// or Lightning invoice is paid from Send like any other recipient.
export function ActivityFoot({ more }) {
  return <>{more}</>;
}

// Get coins, by the history's heading: the faucet's page.
export function GetCoinsLink({ onClick }) {
  return (
    <PressDepth depth={0} onClick={onClick} className={TEXT_ACTION}>
      <svg viewBox="0 -960 960 960" fill="currentColor" aria-hidden="true" className="size-[20px]">
        <path d={COINS_ICON} />
      </svg>
      Get coins
    </PressDepth>
  );
}

export const EXPLORE_ICON =
  "m300-300 280-80 80-280-280 80-80 280Zm180-120q-25 0-42.5-17.5T420-480q0-25 17.5-42.5T480-540q25 0 42.5 17.5T540-480q0 25-17.5 42.5T480-420Zm0 340q-83 0-156-31.5T197-197q-54-54-85.5-127T80-480q0-83 31.5-156T197-763q54-54 127-85.5T480-880q83 0 156 31.5T763-763q54 54 85.5 127T880-480q0 83-31.5 156T763-197q-54 54-127 85.5T480-80Zm0-80q133 0 226.5-93.5T800-480q0-133-93.5-226.5T480-800q-133 0-226.5 93.5T160-480q0 133 93.5 226.5T480-160Zm0-320Z";

// In the settings, behind a hold: backing up is rare, and holding guards
// the 12 words against an accidental tap. The sweep is the accent, as a
// held control's is.
export function BackupWordsButton({ onClick }) {
  return (
    <HoldToConfirm onConfirm={onClick} duration={1000} resetAfter={600} confirmLabel="Backup" className="h-11! w-full rounded-full! text-[14px]!">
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

// A new wallet's Activity, as the prerendered shell shows it.
export function NewWalletShell({ balance }) {
  const nothing = () => {};
  return (
    <WalletFrame
      tab="activity"
      onSelect={nothing}
      onScan={nothing}
      top={<Balance balance={balance} usd="" />}
      corners={<PeopleToggles round contacts={false} back={{ icon: HISTORY_ICON, label: "History", aria: "Show the history" }} settingsOn={false} onContacts={nothing} onSettings={nothing} />}
    >
      <div className="flex min-h-0 flex-1 flex-col">
        <BoxFrame view="history" bare>
          <ActivityLayout history={<NoTransactions />} />
        </BoxFrame>
      </div>
    </WalletFrame>
  );
}
