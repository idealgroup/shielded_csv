// The app's own motion, in the interior components' terms: things that move
// (a pane, the slider, a row) take their spring, and things that change in
// place fade, quickly in and quicker out. Only transform and opacity animate,
// except a banner's height as it opens or closes. MotionConfig in main.jsx
// turns the movement off for reduced motion, leaving the fades.

import { AnimatePresence, motion, useIsPresent } from "motion/react";

export const SPRING = { type: "spring", stiffness: 520, damping: 34, mass: 0.45 };
export const IN = { duration: 0.18, ease: [0.23, 1, 0.32, 1] };
export const OUT = { duration: 0.12, ease: [0.4, 0, 1, 1] };

// For a motion element under AnimatePresence: it rises a little as it fades
// in, and fades out where it is.
export const FADE = {
  initial: { opacity: 0, y: 4 },
  animate: { opacity: 1, y: 0, transition: IN },
  exit: { opacity: 0, transition: OUT },
};

// Content that changes in place, such as a label, an icon or a status: the
// new one fades in while the old one fades out over it. `id` names the
// content, so a change of `id` is what animates.
export function Swap({ id, className = "", children }) {
  return (
    <span className={`relative inline-flex ${className}`}>
      <AnimatePresence initial={false} mode="popLayout">
        <motion.span key={id} {...FADE} className="inline-flex min-w-0 max-w-full items-center gap-[inherit]">
          {children}
        </motion.span>
      </AnimatePresence>
    </span>
  );
}

// A section that opens to its height as it appears and closes as it goes,
// so what is below it moves rather than jumps.
export function Collapse({ children }) {
  return (
    <motion.div
      initial={{ height: 0, opacity: 0 }}
      animate={{ height: "auto", opacity: 1, transition: { height: SPRING, opacity: IN } }}
      exit={{ height: 0, opacity: 0, transition: { height: SPRING, opacity: OUT } }}
      style={{ overflow: "hidden" }}
    >
      {children}
    </motion.div>
  );
}

// A tab's pane. A leaving pane takes no taps.
const PANE = {
  enter: (dir) => ({ opacity: 0, x: dir * 24 }),
  shown: { opacity: 1, x: 0, transition: { x: SPRING, opacity: IN } },
  gone: (dir) => ({ opacity: 0, x: dir * -12, transition: OUT }),
};

export function Pane({ ref, dir, children }) {
  const present = useIsPresent();
  return (
    <motion.div
      ref={ref}
      custom={dir}
      variants={PANE}
      initial="enter"
      animate="shown"
      exit="gone"
      inert={!present}
      className="relative flex min-h-0 flex-1 flex-col overflow-y-auto"
    >
      {children}
    </motion.div>
  );
}
