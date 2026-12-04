// The wallet's screens in the browser's history, so the browser's own back
// (a phone's back gesture or button, the back button of a desktop browser)
// steps back inside the wallet, as × does, instead of leaving it.
//
// The page stays one document. What is open is the app's state, as ever: a
// screen says, while it shows, how many steps back it stands for
// (`useBackSteps`), and the history follows their sum with plain markers
// (`history.state`, never the URL, so the address bar and the links read
// from it are untouched): one entry per step above the page's own. Back
// does what Escape does (`back`, by default an Escape keydown on the
// document): the innermost ×, or the modal dialog or popover on show. ×
// and Escape change the state, and the history follows it; back
// moves the history, and the state follows it. Either way the two agree
// once they settle:
//
// - more entries than steps (a × pressed, a tab chosen) go back to the
//   step on show;
// - more steps than entries (a screen opened) go forward over the entries
//   left by going back, where they are there and at the same address, else
//   push new ones, so a back that changed nothing (a × that is disabled,
//   or one that stays, as the send window's Cancel does) leaves the entry
//   it took;
// - forward onto an entry whose screen is closed goes back to the one on
//   show, so forward never opens anything;
// - an entry of this page from before it loaded again (a reload on a
//   screen) opens nothing: the page starts at Home, and the entry it
//   loaded on is its own again, without the marker.
//
// Without a usable History API (a test's DOM, the prerender) it does
// nothing, and × and Escape work as they do anyway.

import { useLayoutEffect } from "react";

const KEY = "glassScreen";
// How long a move the history was asked for may take before the state it
// landed on is read without its popstate.
const LOST_MS = 1000;

const markerOf = (state) => (state && typeof state === "object" ? state[KEY] : undefined) ?? null;

function withoutMarker(state) {
  if (!state || typeof state !== "object" || !(KEY in state)) return state;
  const { [KEY]: _, ...rest } = state;
  return Object.keys(rest).length ? rest : null;
}

// `win`: the window whose history the screens are kept in (none: nothing
// is kept). `back`: what a step back does.
export function createScreenHistory(win, { back } = {}) {
  const history = win?.history;
  const active = typeof history?.pushState === "function" && typeof history.go === "function" && typeof win.addEventListener === "function";
  const open = new Map();
  const steps = () => {
    let n = 0;
    for (const count of open.values()) n += count;
    return n;
  };
  const escape = back ?? (() => win.document.dispatchEvent(new win.KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true })));

  // The entry the history is on (0: the page's own), and the address each
  // entry up to the last known one was made at.
  let depth = 0;
  let entries = [];
  // A move asked of the history and not yet landed; steps back still to
  // take for a back over several entries; a reconcile already queued.
  let moving = null;
  let backs = 0;
  let stepping = false;
  let queued = false;
  // The marker of the entry the page loaded on, from before it loaded again.
  let reloaded = null;
  const session = `${Date.now().toString(36)}${Math.random().toString(36).slice(2)}`;

  const href = () => win.location.href;
  const travel = (delta) => {
    win.clearTimeout(moving);
    moving = win.setTimeout(lost, LOST_MS);
    history.go(delta);
  };
  // A move that never said where it landed: read where the history is.
  function lost() {
    moving = null;
    const marker = markerOf(history.state);
    depth = marker?.session === session ? marker.depth : 0;
    reconcile();
  }

  function reconcile() {
    if (moving || stepping) return;
    const want = steps();
    if (want < depth) return travel(want - depth);
    if (want === depth) return;
    const at = href();
    if (entries.length > want && entries.slice(depth + 1, want + 1).every((made) => made === at)) return travel(want - depth);
    entries.length = depth + 1;
    for (let i = depth + 1; i <= want; i++) {
      history.pushState({ [KEY]: { session, depth: i } }, "");
      entries.push(at);
    }
    depth = want;
  }
  const changed = () => {
    if (!active || queued) return;
    queued = true;
    Promise.resolve().then(() => {
      queued = false;
      reconcile();
    });
  };

  // Steps back, one at a time: each waits for the screen to answer the one
  // before. One that closes nothing ends them.
  const closeSteps = (n) => {
    backs = n;
    if (!stepping) step();
  };
  function step() {
    if (backs <= 0) {
      stepping = false;
      return changed();
    }
    stepping = true;
    backs -= 1;
    const before = steps();
    escape();
    win.setTimeout(() => {
      if (backs > 0 && steps() < before) return step();
      backs = 0;
      stepping = false;
      changed();
    }, 0);
  }

  const onPopState = (event) => {
    const marker = markerOf(event.state);
    const ours = !!moving;
    win.clearTimeout(moving);
    moving = null;
    if (marker && marker.session !== session) {
      // An entry of this page from before it loaded again. One that was
      // ahead of the entry the page loaded on goes back to it; one behind
      // it goes on back to that load's own entry, so back keeps leaving.
      const ahead = reloaded && marker.session === reloaded.session && marker.depth > reloaded.depth;
      depth = 0;
      if (!ahead && !ours && steps() > 0) closeSteps(steps());
      travel(ahead ? reloaded.depth - marker.depth : -marker.depth);
      return;
    }
    if (marker) depth = marker.depth;
    else {
      // The page's own entry, or one a link's fragment made: then the
      // entries made ahead of it are gone.
      if (entries[0] !== href()) entries = [href()];
      depth = 0;
    }
    if (!ours && depth < steps()) closeSteps(steps() - depth);
    else changed();
  };

  if (active) {
    entries = [href()];
    const marker = markerOf(history.state);
    if (marker) {
      reloaded = marker;
      history.replaceState(withoutMarker(history.state), "");
    }
    win.addEventListener("popstate", onPopState);
  }

  // `count`: how many steps back the caller's screen stands for while it
  // shows (0, false or nothing: none).
  function useBackSteps(count) {
    const n = Math.max(0, Math.floor(Number(count) || 0));
    useLayoutEffect(() => {
      if (!n) return;
      const token = {};
      open.set(token, n);
      changed();
      return () => {
        open.delete(token);
        changed();
      };
    }, [n]);
  }

  return {
    useBackSteps,
    // For tests: where the history and the screens stand.
    status: () => ({ depth, steps: steps(), moving: !!moving, stepping }),
    dispose: () => {
      if (active) win.removeEventListener("popstate", onPopState);
      win?.clearTimeout?.(moving);
    },
  };
}

const screens = createScreenHistory(typeof window === "undefined" ? null : window);
export const useBackSteps = screens.useBackSteps;
