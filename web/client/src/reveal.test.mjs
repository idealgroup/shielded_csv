import assert from "node:assert/strict";
import test from "node:test";
import { reveal } from "./reveal.js";

// Boxes laid out by hand: `top`, `height` on screen, `scrollHeight`, and the
// overflow they scroll with; `scrollBy` moves what is in them.
function box({ top, height, scrollHeight = height, overflowY = "auto", parent = null }) {
  const el = {
    parentElement: parent, top, height, scrollTop: 0, scrollHeight, clientHeight: height, overflowY, scrolled: [],
    getBoundingClientRect: () => ({ top: el.top, bottom: el.top + el.height }),
    scrollBy({ top: by }) { el.scrollTop += by; el.scrolled.push(by); },
  };
  return el;
}
globalThis.getComputedStyle = (el) => ({ overflowY: el.overflowY });

test("an opened row under the tab bar is brought into view by every box that scrolls, up to the frame", () => {
  const frame = box({ top: 0, height: 600, overflowY: "visible" });
  // The pane above the tab bar ends at 540; the list inside it was laid out
  // taller, to 700, so its own bottom is under the bar.
  const pane = box({ top: 100, height: 440, scrollHeight: 640, parent: frame });
  const clip = box({ top: 100, height: 600, overflowY: "hidden", scrollHeight: 900, parent: pane });
  const list = box({ top: 100, height: 600, scrollHeight: 700, parent: clip });
  // The row's actions end at 690: inside the list's box, under the bar.
  const row = { parentElement: list, getBoundingClientRect: () => ({ top: 560, bottom: 690 }) };
  reveal(row, frame, "instant");
  assert.deepEqual(list.scrolled, [], "the row is inside the list's own box");
  assert.deepEqual(clip.scrolled, [], "a box that only clips is not scrolled");
  assert.deepEqual(pane.scrolled, [150], "the pane brings it above the tab bar");
  assert.deepEqual(frame.scrolled, []);
});

test("the innermost box scrolls first, and the next only by what is left", () => {
  const frame = box({ top: 0, height: 600, overflowY: "visible" });
  const pane = box({ top: 0, height: 500, scrollHeight: 800, parent: frame });
  // The list can scroll 40 more; the row needs 100.
  const list = box({ top: 0, height: 560, scrollHeight: 600, parent: pane });
  const row = { parentElement: list, getBoundingClientRect: () => ({ top: 500, bottom: 660 }) };
  reveal(row, frame, "instant");
  assert.deepEqual(list.scrolled, [40]);
  assert.deepEqual(pane.scrolled, [120], "660 - 40 moved, less the pane's 500");
});

test("a row above the view scrolls back up to its top", () => {
  const frame = box({ top: 0, height: 600, overflowY: "visible" });
  const list = box({ top: 100, height: 400, scrollHeight: 900, parent: frame });
  list.scrollTop = 300;
  const row = { parentElement: list, getBoundingClientRect: () => ({ top: 40, bottom: 120 }) };
  reveal(row, frame, "instant");
  assert.deepEqual(list.scrolled, [-60]);
});

test("a box whose scroll moves the row at once is not counted twice", () => {
  // As Chrome does for an instant scroll: the row's bounds follow every box
  // around it as soon as that box scrolls.
  const frame = box({ top: 0, height: 600, overflowY: "visible" });
  const pane = box({ top: 0, height: 500, scrollHeight: 800, parent: frame });
  const list = box({ top: 0, height: 560, scrollHeight: 600, parent: pane });
  const row = {
    parentElement: list,
    getBoundingClientRect: () => ({ top: 500 - list.scrollTop - pane.scrollTop, bottom: 660 - list.scrollTop - pane.scrollTop }),
  };
  reveal(row, frame, "instant");
  assert.deepEqual(list.scrolled, [40]);
  assert.deepEqual(pane.scrolled, [120], "the row's bottom ends at the pane's");
  assert.equal(row.getBoundingClientRect().bottom, 500);
});
