import { useId, useRef } from "react";
import { motion } from "motion/react";
import { activityTabLabel } from "./activity-view.js";
import { SPRING } from "./motion.jsx";

// Activity's segments as quiet tabs: equal plain labels over a hairline, the
// chosen one in full ink and semibold with an underline on the hairline
// (sliding between tabs, unless the device asks for reduced motion), the rest
// grey, so the row does not compete with the list under it. One choice, as
// a radio group named `label`: arrows move and choose, Home and End go to
// either end. While `waiting` (what waits on you, the count on Activity's
// tab in the tab bar) is above zero, Pending carries a dot after its label,
// and its name says the count (`activityTabLabel`). Add contact's Scan and
// Paste, and Send to multiple recipients' Contacts and Addresses, are the
// same tabs; an option `disabled` is greyed and not chosen.
// Each instance's underline is its own (`layoutId`), so it never slides
// in from another's.
export function ActivityTabs({ label, options, value, onChange, waiting = 0 }) {
  const buttons = useRef([]);
  const underline = useId();
  const count = options.length;
  const at = Math.max(0, options.findIndex((option) => option.value === value));
  const go = (i) => {
    const next = (i + count) % count;
    if (options[next].disabled) return;
    buttons.current[next]?.focus();
    if (next !== at) onChange(options[next].value);
  };
  const onKeyDown = (event, i) => {
    const next = { ArrowRight: i + 1, ArrowDown: i + 1, ArrowLeft: i - 1, ArrowUp: i - 1, Home: 0, End: count - 1 }[event.key];
    if (next === undefined) return;
    event.preventDefault();
    go(next);
  };
  return (
    <div
      role="radiogroup"
      aria-label={label}
      className="grid select-none border-b border-black/15 dark:border-white/20"
      style={{ gridTemplateColumns: `repeat(${count}, minmax(0, 1fr))`, touchAction: "manipulation" }}
    >
      {options.map((option, i) => {
        const chosen = i === at;
        const dot = option.value === "pending" && waiting > 0;
        return (
          <button
            key={option.value}
            ref={(node) => { buttons.current[i] = node; }}
            type="button"
            role="radio"
            aria-checked={chosen}
            aria-label={activityTabLabel(option, waiting)}
            tabIndex={chosen ? 0 : -1}
            disabled={option.disabled}
            onClick={() => go(i)}
            onKeyDown={(event) => onKeyDown(event, i)}
            className={`relative -mb-px flex h-9 cursor-default items-center justify-center gap-1.5 whitespace-nowrap rounded-t-md text-[13px] leading-[18px] tracking-[-0.01em] outline-none disabled:opacity-40 focus-visible:shadow-[inset_0_0_0_1px_#000000] dark:focus-visible:shadow-[inset_0_0_0_1px_#ffffff] ${chosen ? "font-semibold" : "font-normal text-black/55 dark:text-white/55"}`}
          >
            {option.label}
            {dot && <span aria-hidden className="size-1.5 shrink-0 rounded-full bg-black dark:bg-white" />}
            {chosen && <motion.span aria-hidden layoutId={underline} transition={SPRING} className="absolute inset-x-0 bottom-0 h-0.5 bg-black dark:bg-white" />}
          </button>
        );
      })}
    </div>
  );
}
