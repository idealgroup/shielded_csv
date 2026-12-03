"use client";

import {
  useCallback,
  useEffect,
  useId,
  useLayoutEffect,
  useRef,
  useState,
} from "react";
import {
  AnimatePresence,
  animate,
  motion,
  useMotionValue,
  useReducedMotion,
  useTransform,
} from "motion/react";

// The knob's ring is for the keyboard: a focus that follows Tab. A focus the
// app gives it (the pad opening) is not shown one, whatever the browser's
// heuristic says after a key press elsewhere.
let tabbedAt = -Infinity;
if (typeof document !== "undefined") {
  document.addEventListener("keydown", (event) => {
    if (event.key === "Tab") tabbedAt = event.timeStamp;
  }, true);
}

const CELL = { type: "spring", stiffness: 520, damping: 34, mass: 0.45 } as const;
const CROSSFADE = {
  type: "spring",
  stiffness: 260,
  damping: 34,
  mass: 0.8,
} as const;
const INSTANT = { duration: 0 } as const;

const KNOB = 44;
const INSET = 8;
const KEY_HOLD = 600;
const THRESHOLD = 0.82;
const FADE_BY = 0.6;

const useIsomorphicLayoutEffect =
  typeof window === "undefined" ? useEffect : useLayoutEffect;

export type UseSlideToConfirmOptions = {
  onConfirm: () => void | boolean;
  label?: string;
  threshold?: number;
  resetAfter?: number;
  disabled?: boolean;
};

export function useSlideToConfirm({
  onConfirm,
  label = "Slide to confirm",
  threshold = THRESHOLD,
  resetAfter = 0,
  disabled = false,
}: UseSlideToConfirmOptions) {
  const trackRef = useRef<HTMLDivElement>(null);
  const reduced = useReducedMotion();
  const x = useMotionValue(0);
  const travel = useMotionValue(0);
  const [max, setMax] = useState(0);
  const [confirmed, setConfirmed] = useState(false);
  const locked = useRef(false);
  const held = useRef<ReturnType<typeof setTimeout> | null>(null);

  const confirm = useRef(onConfirm);
  confirm.current = onConfirm;

  const fill = useTransform(() => x.get() - travel.get());
  // Nothing of the fill shows around the knob at rest: it comes in as the
  // knob leaves.
  const fillShown = useTransform(() => Math.min(1, x.get() / 12));
  const hint = useTransform(
    () => 1 - Math.min(1, x.get() / Math.max(1, travel.get() * FADE_BY)),
  );

  const settle = useCallback(
    (to: number) => animate(x, to, reduced ? INSTANT : CELL),
    [x, reduced],
  );

  useIsomorphicLayoutEffect(() => {
    const track = trackRef.current;
    if (!track) return;
    const measure = () => {
      const next = Math.max(0, track.clientWidth - KNOB - INSET);
      travel.set(next);
      setMax(next);
      x.set(locked.current ? next : Math.min(x.get(), next));
    };
    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(track);
    return () => observer.disconnect();
  }, [travel, x]);

  const finish = () => {
    if (locked.current) return;
    if (disabled) {
      settle(0);
      return;
    }
    if (confirm.current() === false) {
      settle(0);
      return;
    }
    locked.current = true;
    setConfirmed(true);
    settle(max);
  };

  const reset = useCallback(() => {
    locked.current = false;
    setConfirmed(false);
    settle(0);
  }, [settle]);

  useEffect(() => () => clearTimeout(held.current ?? undefined), []);

  useEffect(() => {
    if (!confirmed || resetAfter <= 0) return;
    const back = setTimeout(reset, resetAfter);
    return () => clearTimeout(back);
  }, [confirmed, resetAfter, reset]);

  const knobProps = {
    type: "button" as const,
    "aria-label": label,
    "aria-disabled": disabled || confirmed || undefined,
    drag: disabled || confirmed ? (false as const) : ("x" as const),
    dragConstraints: { left: 0, right: max },
    dragElastic: 0,
    dragMomentum: false,
    onDragStart: () => {
      if (!held.current) return;
      clearTimeout(held.current);
      held.current = null;
    },
    onDragEnd: () => {
      if (max > 0 && x.get() >= max * threshold) finish();
      else settle(0);
    },
    onKeyDown: (e: React.KeyboardEvent) => {
      if (e.key !== "Enter" && e.key !== " ") return;
      e.preventDefault();
      if (e.repeat || held.current || locked.current || disabled) return;
      animate(x, max, reduced ? INSTANT : { duration: KEY_HOLD / 1000, ease: "linear" });
      held.current = setTimeout(() => {
        held.current = null;
        finish();
      }, KEY_HOLD);
    },
    onKeyUp: (e: React.KeyboardEvent) => {
      if ((e.key !== "Enter" && e.key !== " ") || !held.current) return;
      clearTimeout(held.current);
      held.current = null;
      settle(0);
    },
    onBlur: () => {
      if (!held.current) return;
      clearTimeout(held.current);
      held.current = null;
      settle(0);
    },
    style: { x, width: KNOB, touchAction: "none" as const },
  };

  return { trackRef, knobProps, fill, fillShown, hint, confirmed, reset };
}

function ArrowIcon() {
  return (
    <svg
      width="16"
      height="16"
      viewBox="0 0 16 16"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.5"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
    >
      <path d="M3 8h10M9 4l4 4-4 4" />
    </svg>
  );
}

function CheckIcon() {
  return (
    <svg
      width="16"
      height="16"
      viewBox="0 0 16 16"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.5"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
    >
      <path d="M3.5 8.5 6.5 11.5 12.5 4.5" />
    </svg>
  );
}

// A message the label gives way to while it is passed (`key` names it, so
// a new one fades in over the last); in red for an error. The control's
// owner decides how long it stays.
export type SlideMessage = { key: string | number; text: string; error?: boolean };

export type SlideToConfirmProps = {
  onConfirm: () => void | boolean;
  label?: string;
  confirmedLabel?: string;
  threshold?: number;
  resetAfter?: number;
  disabled?: boolean;
  message?: SlideMessage | null;
  className?: string;
};

export function SlideToConfirm({
  onConfirm,
  label = "Slide to confirm",
  confirmedLabel = "Confirmed",
  threshold = THRESHOLD,
  resetAfter = 0,
  disabled = false,
  message = null,
  className = "",
}: SlideToConfirmProps) {
  const { trackRef, knobProps, fill, fillShown, hint, confirmed } = useSlideToConfirm({
    onConfirm,
    label,
    threshold,
    resetAfter,
    disabled,
  });

  const reduced = useReducedMotion();
  const [ringed, setRinged] = useState(false);
  const hintId = useId();
  const fade = reduced ? INSTANT : CROSSFADE;

  return (
    <div className={`relative w-full ${className}`}>
      <div
        ref={trackRef}
        onFocusCapture={(event) => setRinged(event.timeStamp - tabbedAt < 100)}
        onBlurCapture={() => setRinged(false)}
        className={`relative h-[52px] w-full select-none overflow-hidden rounded-[14px] border border-black bg-white p-1 shadow-[inset_0_1px_2px_rgba(28,25,23,0.07)] transition-[border-color,box-shadow] duration-150 dark:border-white dark:bg-black dark:shadow-[inset_0_1px_2px_rgba(0,0,0,0.4)] ${
          ringed ? "ring-2 ring-black dark:ring-white" : ""
        }`}
      >
        <motion.div
          aria-hidden
          style={{ x: fill, opacity: fillShown }}
          className="absolute inset-0 rounded-[13px] bg-black dark:bg-white"
        />

        <span
          aria-hidden
          className="pointer-events-none absolute inset-0 grid place-items-center whitespace-nowrap px-14 text-[13px] font-medium"
        >
          <motion.span
            initial={false}
            animate={{ opacity: confirmed || message ? 0 : 1 }}
            transition={fade}
            className="col-start-1 row-start-1 min-w-0 max-w-full"
          >
            <motion.span
              style={{ opacity: hint }}
              className="block truncate text-black dark:text-white"
            >
              {label}
            </motion.span>
          </motion.span>
          <motion.span
            initial={false}
            animate={{ opacity: confirmed ? 1 : 0 }}
            transition={fade}
            className="col-start-1 row-start-1 text-white dark:text-black"
          >
            {confirmedLabel}
          </motion.span>
        </span>

        <motion.button
          {...knobProps}
          aria-describedby={hintId}
          className={`relative z-10 grid h-full place-items-center rounded-[10px] border-2 border-white bg-black text-white outline-none dark:border-black dark:bg-white dark:text-black ${
            disabled || confirmed
              ? "cursor-default"
              : "cursor-grab active:cursor-grabbing"
          } ${
            // Disabled, the knob alone is grey: the label says what is
            // missing, in full ink.
            disabled ? "opacity-50" : ""
          }`}
        >
          <motion.span
            aria-hidden
            initial={false}
            animate={{ opacity: confirmed ? 0 : 1 }}
            transition={fade}
            className="col-start-1 row-start-1 grid"
          >
            <ArrowIcon />
          </motion.span>
          <motion.span
            aria-hidden
            initial={false}
            animate={{ opacity: confirmed ? 1 : 0 }}
            transition={fade}
            className="col-start-1 row-start-1 grid"
          >
            <CheckIcon />
          </motion.span>
        </motion.button>

        <span id={hintId} className="sr-only">
          Slide right to confirm, or hold Enter or Space. Releasing early
          cancels and nothing happens.
        </span>

        <span role="status" aria-live="polite" className="sr-only">
          {confirmed ? confirmedLabel : message && !message.error ? message.text : ""}
        </span>
        <span role="alert" className="sr-only">
          {!confirmed && message?.error ? message.text : ""}
        </span>
      </div>

      {/* The message over the label, outside the track, so a greyed slide
          still says it in full. */}
      <span
        aria-hidden
        className="pointer-events-none absolute inset-0 grid place-items-center whitespace-nowrap px-14 text-[13px] font-medium"
      >
        <AnimatePresence initial={false}>
          {message && !confirmed && (
            <motion.span
              key={message.key}
              initial={{ opacity: 0 }}
              animate={{ opacity: 1 }}
              exit={{ opacity: 0 }}
              transition={fade}
              className="col-start-1 row-start-1 min-w-0 max-w-full"
            >
              <motion.span
                style={{ opacity: hint }}
                className={`block truncate ${
                  message.error ? "text-red-600 dark:text-red-400" : "text-black dark:text-white"
                }`}
              >
                {message.text}
              </motion.span>
            </motion.span>
          )}
        </AnimatePresence>
      </span>
    </div>
  );
}
