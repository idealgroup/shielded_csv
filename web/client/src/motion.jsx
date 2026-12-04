// Screen changes fade in place. Other motion uses the interior components'
// spring for controls, expanding rows and notices.

import { AnimatePresence, motion, useIsPresent } from "motion/react";

export const SPRING = { type: "spring", stiffness: 520, damping: 34, mass: 0.45 };
export const IN = { duration: 0.18, ease: [0.23, 1, 0.32, 1] };
export const OUT = { duration: 0.12, ease: [0.4, 0, 1, 1] };

// Fade a motion element in and out in place.
export const FADE = {
  initial: { opacity: 0 },
  animate: { opacity: 1, transition: IN },
  exit: { opacity: 0, transition: OUT },
};

// A fading child of AnimatePresence that holds controls. While it fades out
// it keeps the props of its last render, so a button in it would still act
// on what it showed then; it takes no taps from the moment it starts to leave.
// A step with a focusable field can mount during the initiating tap. Hide
// its outgoing controls immediately so it can fade in on its own.
export function Fade({ ref, as = "div", className, instantExit = false, children }) {
  const present = useIsPresent();
  if (instantExit && !present) return null;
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

// A tab's scrollable pane.
export function Pane({ ref, children }) {
  return (
    <Fade ref={ref} className="relative flex min-h-0 flex-1 flex-col overflow-x-hidden overflow-y-auto">
      {children}
    </Fade>
  );
}
