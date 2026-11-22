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

// A fading child of AnimatePresence that holds controls. While it fades out
// it keeps the props of its last render, so a button in it would still act
// on what it showed then; it takes no taps from the moment it starts to leave.
export function Fade({ ref, as = "div", className, children }) {
  const present = useIsPresent();
  const Tag = motion[as];
  return (
    <Tag ref={ref} {...FADE} inert={!present} className={className}>
      {children}
    </Tag>
  );
}

// Content that changes in place, such as a label, an icon or a status: the
// new one fades in while the old one fades out over it. `id` names the
// content, so a change of `id` is what animates.
export function Swap({ id, className = "", children }) {
  return (
    <span className={`relative inline-flex ${className}`}>
      <AnimatePresence initial={false} mode="popLayout">
        <motion.span key={id} {...FADE} className="inline-flex min-w-0 max-w-full items-center gap-[inherit] whitespace-nowrap">
          {children}
        </motion.span>
      </AnimatePresence>
    </span>
  );
}

// A section that opens to its height as it appears and closes as it goes,
// so what is below it moves rather than jumps; Motion measures the height.
export function Collapse({ children }) {
  return (
    <motion.div
      initial={{ height: 0, opacity: 0 }}
      animate={{ height: "auto", opacity: 1, transition: { height: SPRING, opacity: IN } }}
      exit={{ height: 0, opacity: 0, transition: { height: SPRING, opacity: OUT } }}
      style={{ overflow: "hidden" }}
    >
      {/* flow-root: a child's margin counts in the height, not past it. */}
      <div className="flow-root">{children}</div>
    </motion.div>
  );
}

// One view giving way to the next, as a swipe: the new one comes in from
// the side of `dir` (1 from the right, -1 from the left) as the old one goes
// out the other, on the snap carousel's spring, both fading a little. Its
// AnimatePresence takes `custom={dir}` and mode="popLayout", so the old one
// leaves with the newest direction and out of the layout. Only the part
// that changes slides; its frame clips it. A leaving view takes no taps.
const SLIDE = {
  enter: (dir) => ({ opacity: 0, x: `${dir * 100}%` }),
  shown: { opacity: 1, x: 0, transition: { x: SPRING, opacity: { duration: 0.22 } } },
  gone: (dir) => ({ opacity: 0, x: `${dir * -100}%`, transition: { x: SPRING, opacity: { duration: 0.22 } } }),
};

export function Slide({ ref, dir, className = "", children }) {
  const present = useIsPresent();
  return (
    <motion.div
      ref={ref}
      custom={dir}
      variants={SLIDE}
      initial="enter"
      animate="shown"
      exit="gone"
      inert={!present}
      className={className}
    >
      {children}
    </motion.div>
  );
}

// A tab's pane.
export function Pane({ ref, dir, children }) {
  return (
    <Slide ref={ref} dir={dir} className="relative flex min-h-0 flex-1 flex-col overflow-x-hidden overflow-y-auto">
      {children}
    </Slide>
  );
}
