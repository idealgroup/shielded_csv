// Bring `el` into view within the wallet's frame: every box between it and
// `stop` (the frame, never scrolled itself) that scrolls is scrolled, the
// innermost first, by as little as shows it, as `scrollIntoView({ block:
// "nearest" })` would, but without scrolling the page or a box that only
// clips. The nearest scrolling box alone is not enough: where it is laid out
// taller than the box around it (a short window), what it shows can still be
// under the tab bar.
export function reveal(el, stop = null, behavior = "smooth") {
  if (!el) return;
  // Where `el` is, read once before any box scrolls: an instant scroll
  // moves its bounds at once and a smooth one only later, so each box's
  // part is projected from this reading and what the boxes inside it took
  // (`moved`), never from bounds read after one of them scrolled.
  const at = el.getBoundingClientRect();
  // How far the boxes scrolled so far have moved `el` up.
  let moved = 0;
  for (let box = el.parentElement; box && box !== stop; box = box.parentElement) {
    const range = box.scrollHeight - box.clientHeight;
    if (range <= 0 || !/^(auto|scroll)$/.test(getComputedStyle(box).overflowY)) continue;
    const shown = box.getBoundingClientRect();
    const top = at.top - moved;
    const bottom = at.bottom - moved;
    const wanted = bottom > shown.bottom ? bottom - shown.bottom : top < shown.top ? top - shown.top : 0;
    // As far as the box can go.
    const by = Math.max(-box.scrollTop, Math.min(range - box.scrollTop, wanted));
    if (!by) continue;
    box.scrollBy({ top: by, behavior });
    moved += by;
  }
}
