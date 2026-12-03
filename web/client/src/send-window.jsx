import { useEffect, useRef, useState } from "react";
import { useReducedMotion } from "motion/react";

// The window between a slide that moves money and the payment itself:
// "Sending in 5…", counting down each second, with Cancel. Nothing is
// signed, queued or reserved during it: the payment's own call is made
// only when it reaches zero (`run`), and a Cancel, the page being left, or
// the screen that started it unmounting ends it with nothing made.
export const SEND_WINDOW_MS = 5000;
const SECOND = 1000;
const SECONDS = SEND_WINDOW_MS / SECOND;

// `start(run, { onCancel })` opens the window (false where one is open
// already); `cancel()` closes it, calling `onCancel`, and says whether one
// was open; `left`, the seconds shown, 0 when none is open; `active()`,
// whether one is open as of now, for a handler that runs before the next
// render. Leaving the page (`pagehide`) cancels; unmounting ends it with
// neither `run` nor `onCancel`, so nothing fires once the screen is gone.
export function useSendWindow() {
  const [left, setLeft] = useState(0);
  const open = useRef(null);
  const cancel = () => {
    const was = open.current;
    if (!was) return false;
    clearTimeout(was.timer);
    open.current = null;
    setLeft(0);
    was.onCancel?.();
    return true;
  };
  const start = (run, { onCancel } = {}) => {
    if (open.current) return false;
    const mine = { left: SECONDS, timer: null, onCancel };
    // Named, so a test harness can tell a second of the window from other timers.
    const sendWindowSecond = () => {
      if (open.current !== mine) return;
      mine.left -= 1;
      if (mine.left > 0) {
        setLeft(mine.left);
        mine.timer = setTimeout(sendWindowSecond, SECOND);
        return;
      }
      open.current = null;
      setLeft(0);
      run();
    };
    open.current = mine;
    setLeft(mine.left);
    mine.timer = setTimeout(sendWindowSecond, SECOND);
    return true;
  };
  const leave = useRef(cancel);
  leave.current = cancel;
  useEffect(() => {
    const hide = () => leave.current();
    if (typeof window !== "undefined") window.addEventListener?.("pagehide", hide);
    return () => {
      if (typeof window !== "undefined") window.removeEventListener?.("pagehide", hide);
      if (open.current) clearTimeout(open.current.timer);
      open.current = null;
    };
  }, []);
  return { counting: left > 0, left, start, cancel, active: () => open.current !== null };
}

// The bar shown in place of the slide while the window is open: the
// seconds left, announced politely as each one passes, a fill that drains
// over the window (still, a step a second, with reduced motion), and
// Cancel. Cancel takes the focus as the bar opens, so a slide made from the
// keyboard can be undone from it.
export function SendWindowBar({ left, onCancel, className = "" }) {
  const reduced = useReducedMotion();
  const cancelRef = useRef(null);
  useEffect(() => { cancelRef.current?.focus?.({ preventScroll: true }); }, []);
  return (
    <div className={`relative isolate flex h-[52px] w-full select-none items-center overflow-hidden rounded-[14px] border border-black bg-white text-[13px] font-medium dark:border-white dark:bg-black ${className}`}>
      <div
        aria-hidden="true"
        className={`absolute inset-0 origin-left bg-black dark:bg-white ${reduced ? "" : "send-window-drain"}`}
        style={reduced ? { transform: `scaleX(${left / SECONDS})` } : { animationDuration: `${SEND_WINDOW_MS}ms` }}
      />
      {/* Over the fill and the track alike: each shows the other's colour. */}
      <p role="status" aria-live="polite" className="relative min-w-0 flex-1 truncate pl-4 text-white mix-blend-difference">
        {`Sending in ${left}…`}
      </p>
      <button
        ref={cancelRef}
        type="button"
        aria-label="Cancel sending"
        onClick={onCancel}
        className="relative mr-1 h-[42px] shrink-0 rounded-[10px] px-4 font-semibold text-white underline-offset-2 outline-none mix-blend-difference hover:underline focus-visible:underline focus-visible:outline-2 focus-visible:outline-white"
      >
        Cancel
      </button>
    </div>
  );
}
