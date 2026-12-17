import assert from "node:assert/strict";
import test from "node:test";
import { JSDOM } from "jsdom";
import React, { act } from "react";
import { createScreenHistory } from "./screen-history.js";

// React renders into a page of its own; each test keeps the screens in a
// browser window of its own, whose history starts with the page's entry.
const page = new JSDOM("<body></body>", { url: "https://wallet.test/" });
globalThis.window = page.window;
globalThis.document = page.window.document;
globalThis.IS_REACT_ACT_ENVIRONMENT = true;
const { createRoot } = await import("react-dom/client");

// Makes a move (`move`, the browser's own where `traverse` says so), then
// waits, a few milliseconds at a time, each in React's act so what the
// screens do meanwhile is rendered, until the move has landed and the
// history and the screens agree.
async function settleWith(screens, browser, move, traverse) {
  let landed = !traverse;
  if (traverse) browser.addEventListener("popstate", () => { landed = true; }, { once: true });
  await act(async () => { move?.(); });
  for (let i = 0; i < 100; i++) {
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 2)); });
    const now = screens.status();
    if (landed && !now.moving && !now.stepping && now.depth === now.steps) return;
  }
}

// A wallet whose screens open and close by `set` (a tap, a ×), and whose
// back closes the innermost step, as Escape does, unless `refuse` says the
// × on show is one that stays.
// `navigation`: give the window a Navigation API (see `navigationOf`) with
// these entries of other documents before the page's own.
async function wallet({ url = "https://wallet.test/", state, navigation } = {}) {
  const browser = new JSDOM("<body></body>", { url }).window;
  if (state !== undefined) browser.history.replaceState(state, "");
  if (navigation) navigationOf(browser, navigation);
  let steps = 0, refuse = false, backs = 0, render;
  const screens = createScreenHistory(browser, {
    back: () => {
      backs++;
      if (!refuse && steps > 0) render(steps - 1);
    },
  });
  function Wallet({ count }) {
    screens.useBackSteps(count);
    return null;
  }
  const root = createRoot(document.createElement("div"));
  render = (n) => { steps = n; root.render(React.createElement(Wallet, { count: n })); };
  const settle = (move, traverse = false) => settleWith(screens, browser, move, traverse);
  await settle(() => render(0));
  return {
    browser, screens,
    backs: () => backs,
    steps: () => steps,
    marker: () => browser.history.state?.shieldedCsvScreen ?? null,
    refuse(on) { refuse = on; },
    set: (n) => settle(() => render(n)),
    back: () => settle(() => browser.history.back(), true),
    forward: () => settle(() => browser.history.forward(), true),
    go: (delta) => settle(() => browser.history.go(delta), true),
    close: async () => { await act(async () => root.unmount()); screens.dispose(); },
  };
}

test("screen history: without a History API the steps are kept nowhere", async () => {
  const screens = createScreenHistory(null);
  function Screen() {
    screens.useBackSteps(2);
    return null;
  }
  const root = createRoot(document.createElement("div"));
  await act(async () => root.render(React.createElement(Screen)));
  assert.deepEqual(screens.status(), { depth: 0, steps: 2, moving: false, stepping: false });
  await act(async () => root.unmount());
});

test("screen history: each step opened is an entry, marked in its state and at the same address", async () => {
  const app = await wallet({ url: "https://wallet.test/?x=1#keep" });
  try {
    assert.equal(app.browser.history.length, 1);
    await app.set(1);
    assert.equal(app.browser.history.length, 2);
    assert.equal(app.marker().depth, 1);
    assert.equal(app.browser.location.href, "https://wallet.test/?x=1#keep", "the address is untouched");
    await app.set(3);
    assert.equal(app.browser.history.length, 4);
    assert.equal(app.marker().depth, 3);
    // A × that closes two steps goes back over both.
    await app.set(1);
    assert.equal(app.marker().depth, 1);
    assert.equal(app.screens.status().depth, 1);
    await app.set(0);
    assert.equal(app.marker(), null, "back on the page's own entry");
    assert.equal(app.backs(), 0, "closing by state never steps back itself");
  } finally { await app.close(); }
});

test("screen history: back closes one step, as Escape does, and the history follows", async () => {
  const app = await wallet();
  try {
    await app.set(2);
    await app.back();
    assert.equal(app.backs(), 1);
    assert.equal(app.steps(), 1);
    assert.equal(app.marker().depth, 1);
    await app.back();
    assert.equal(app.backs(), 2);
    assert.equal(app.steps(), 0);
    assert.equal(app.marker(), null);
  } finally { await app.close(); }
});

test("screen history: forward after back opens nothing and lands where the screens are", async () => {
  const app = await wallet();
  try {
    await app.set(2);
    await app.back();
    await app.back();
    assert.equal(app.steps(), 0);
    await app.forward();
    assert.equal(app.steps(), 0, "no screen opens again");
    assert.equal(app.marker(), null, "the history goes back to the page's own entry");
    assert.equal(app.backs(), 2, "and steps nothing back");
    // A screen opened then goes forward over the entries left, and makes none.
    const length = app.browser.history.length;
    await app.set(1);
    assert.equal(app.browser.history.length, length);
    assert.equal(app.marker().depth, 1);
  } finally { await app.close(); }
});

test("screen history: a back that closes nothing goes forward onto the same entry again", async () => {
  const app = await wallet();
  try {
    await app.set(1);
    const length = app.browser.history.length;
    app.refuse(true);
    await app.back();
    assert.equal(app.backs(), 1);
    assert.equal(app.steps(), 1, "the screen stays");
    assert.equal(app.marker().depth, 1, "and so does its entry");
    assert.equal(app.browser.history.length, length, "taken again, not made anew");
    app.refuse(false);
    await app.back();
    assert.equal(app.steps(), 0);
  } finally { await app.close(); }
});

test("screen history: back over several entries closes a step for each", async () => {
  const app = await wallet();
  try {
    await app.set(3);
    await app.go(-2);
    assert.equal(app.backs(), 2);
    assert.equal(app.steps(), 1);
    assert.equal(app.marker().depth, 1);
  } finally { await app.close(); }
});

test("screen history: a load on a step's entry starts on the page's own, and its older entries open nothing", async () => {
  // The page loaded again on the entry of its second step, its first and
  // third around it.
  const before = { shieldedCsvScreen: { session: "earlier", depth: 2 } };
  const browser = new JSDOM("<body></body>", { url: "https://wallet.test/" }).window;
  browser.history.pushState({ shieldedCsvScreen: { session: "earlier", depth: 1 } }, "");
  browser.history.pushState(before, "");
  browser.history.pushState({ shieldedCsvScreen: { session: "earlier", depth: 3 } }, "");
  await new Promise((resolve) => { browser.addEventListener("popstate", resolve, { once: true }); browser.history.back(); });
  let backs = 0;
  const screens = createScreenHistory(browser, { back: () => { backs++; } });
  const settle = (move) => settleWith(screens, browser, move, true);
  try {
    assert.equal(browser.history.state, null, "the entry it loaded on is the page's own");
    assert.equal(screens.status().depth, 0);
    // Forward onto the step ahead of it comes back to it.
    await settle(() => browser.history.forward());
    assert.equal(browser.history.state, null);
    assert.equal(browser.history.length, 4);
    // Back onto the step behind it goes on to that load's own entry.
    await settle(() => browser.history.back());
    assert.equal(browser.history.state, null);
    assert.equal(backs, 0, "nothing was open to step back");
    await new Promise((resolve) => { browser.addEventListener("popstate", resolve, { once: true }); browser.history.forward(); });
    assert.equal(browser.history.state?.shieldedCsvScreen?.depth, 1, "the old load's own entry was the first");
  } finally { screens.dispose(); }
});

test("screen history: state kept by another's replaceState keeps the marker; a null one is the page's own", async () => {
  const app = await wallet();
  try {
    await app.set(1);
    // As main.jsx takes a link's payload out of the address bar.
    app.browser.history.replaceState(app.browser.history.state, "", "/");
    await app.set(2);
    await app.back();
    assert.equal(app.steps(), 1, "the entry under is the first step's still");
    await app.back();
    assert.equal(app.steps(), 0);
  } finally { await app.close(); }
});

// The page shown again from the back-forward cache, on the entry it is on.
async function shownAgain(app) {
  const { browser } = app;
  const shown = new browser.Event("pageshow");
  shown.persisted = true;
  await act(async () => { browser.dispatchEvent(shown); });
}

// Leaves the page by a link for `url`, which replaces the entries ahead of
// the one it is on (jsdom loads no other document: an entry of another is
// pushed at that address), then comes back to it, `delta` entries back,
// from the back-forward cache: no load, no popstate, a persisted pageshow,
// with `state` for history.state there if given (the marker of another
// entry, as Firefox can report).
async function linkAwayAndBack(app, url, { delta = -1, state } = {}) {
  const { browser } = app;
  browser.navigation.link(url);
  await new Promise((resolve) => {
    const hide = (event) => {
      event.stopImmediatePropagation();
      browser.removeEventListener("popstate", hide, { capture: true });
      resolve();
    };
    browser.addEventListener("popstate", hide, { capture: true });
    browser.history.go(delta);
  });
  if (state === undefined) return shownAgain(app);
  Object.defineProperty(browser.history, "state", { configurable: true, get: () => state });
  try { await shownAgain(app); } finally { delete browser.history.state; }
}

// A Navigation API (jsdom has none) over the window's own session history
// (jsdom's, read where it keeps it): each entry has a key of its own, made
// with it and kept by replaceState, and its address. `before`: addresses of
// other documents' entries ahead of the window's first. `link(url)` pushes
// an entry of another document, as a link away does.
function navigationOf(browser, before = []) {
  const session = browser._sessionHistory;
  const made = new WeakMap();
  let next = 0;
  const mark = (sameDocument) => {
    made.set(session.currentEntry, { key: `key${next++}`, url: browser.location.href, sameDocument });
  };
  const others = before.map((url) => ({ key: `key${next++}`, url, sameDocument: false }));
  mark(true);
  const pushState = browser.history.pushState.bind(browser.history);
  browser.history.pushState = (...args) => {
    pushState(...args);
    mark(true);
  };
  const entries = () => [...others, ...session._entries.map((entry) => made.get(entry))].map((entry, index) => ({ ...entry, index }));
  browser.navigation = {
    get currentEntry() { return entries()[others.length + session._currentIndex]; },
    entries,
    link(url) {
      pushState(null, "", url);
      mark(false);
    },
  };
}

test("screen history: back from a page left by a link keeps none of the entries it replaced, by the Navigation API", async () => {
  const app = await wallet({ navigation: [] });
  try {
    // A screen opened and closed leaves an entry ahead to go forward over.
    await app.set(2);
    await app.set(0);
    const at = "https://wallet.test/";
    const explorer = "https://wallet.test/explorer";
    await linkAwayAndBack(app, explorer);
    assert.equal(app.browser.location.href, at);
    // Opening a screen makes its entry again instead of going forward onto
    // the explorer's.
    await app.set(1);
    assert.equal(app.browser.location.href, at, "still on the wallet");
    assert.equal(app.browser.history.length, 2, "its entry made again");
    assert.equal(app.marker().depth, 1);
    await app.set(0);
    assert.equal(app.marker(), null);
  } finally { await app.close(); }
});

test("screen history: an entry of another document at the same address is not the page's, by the Navigation API", async () => {
  const app = await wallet({ navigation: [] });
  try {
    await app.set(2);
    await app.set(0);
    // A link to the same address: only the document tells.
    const at = "https://wallet.test/";
    await linkAwayAndBack(app, at);
    await app.set(1);
    assert.equal(app.browser.history.length, 2, "its entry made again");
    assert.equal(app.marker().depth, 1);
    await app.set(0);
    assert.equal(app.marker(), null);
  } finally { await app.close(); }
});

test("screen history: back onto a step from a page left by a link keeps its entry and those under it", async () => {
  const app = await wallet({ navigation: [] });
  try {
    await app.set(3);
    await app.set(1);
    const at = "https://wallet.test/";
    const explorer = "https://wallet.test/explorer";
    await linkAwayAndBack(app, explorer);
    assert.equal(app.screens.status().depth, 1);
    await app.set(2);
    assert.equal(app.browser.location.href, at, "still on the wallet");
    assert.equal(app.browser.history.length, 3, "the explorer's entry replaced");
    assert.equal(app.marker().depth, 2);
    // Closing goes back over the entries under it, as before it left.
    await app.set(0);
    assert.equal(app.marker(), null);
  } finally { await app.close(); }
});

test("screen history: back from a page left by a link onto an earlier entry goes by its key, not history.state", async () => {
  const app = await wallet({ navigation: [] });
  try {
    // Activity, a filter chosen then All again: the filter's entry is ahead.
    await app.set(1);
    await app.set(2);
    await app.set(1);
    const activity = app.browser.history.state;
    const at = "https://wallet.test/";
    const explorer = "https://wallet.test/explorer";
    // Back two entries in one move from the explorer, onto the page's own,
    // while history.state still reads Activity's.
    const length = app.browser.history.length;
    await linkAwayAndBack(app, explorer, { delta: -2, state: activity });
    assert.equal(app.browser.location.href, at);
    // Shown again on the page's own entry, Activity closes, as back over it
    // does, and the history stays there rather than going forward to it.
    assert.equal(app.backs(), 1, "back closed the step it went over");
    assert.equal(app.steps(), 0);
    assert.equal(app.screens.status().depth, 0);
    assert.equal(app.marker(), null, "still on the page's own entry");
    assert.equal(app.browser.history.length, length);
    // Choosing the filter again makes its entry again instead of going
    // forward onto the explorer's.
    await app.set(2);
    assert.equal(app.browser.location.href, at, "still on the wallet");
    assert.equal(app.browser.history.length, 3, "the explorer's entry replaced");
    assert.equal(app.marker().depth, 2);
    await app.set(0);
    assert.equal(app.marker(), null);
  } finally { await app.close(); }
});

test("screen history: back to the page from one it left by traversal keeps the entries the browser still has", async () => {
  const app = await wallet({ navigation: ["https://other.test/"] });
  try {
    await app.set(2);
    await app.set(0);
    const length = app.browser.history.length;
    // Left by back and shown again by forward: the entries ahead are the
    // page's own still, as the Navigation API says.
    await shownAgain(app);
    await app.set(1);
    assert.equal(app.browser.history.length, length, "forward over the entry left, none made");
    assert.equal(app.marker().depth, 1);
    await app.set(2);
    assert.equal(app.browser.history.length, length);
    assert.equal(app.marker().depth, 2);
    await app.set(0);
    assert.equal(app.marker(), null);
  } finally { await app.close(); }
});

test("screen history: without the Navigation API, back to the page from one it left by traversal keeps every entry ahead", async () => {
  const app = await wallet();
  try {
    await app.set(2);
    await app.set(0);
    const length = app.browser.history.length;
    // Left by back or forward and shown again: the entries ahead are kept.
    await shownAgain(app);
    await app.set(1);
    assert.equal(app.browser.history.length, length, "forward over the entry left, none made");
    assert.equal(app.marker().depth, 1);
    await app.set(2);
    assert.equal(app.browser.history.length, length);
    assert.equal(app.marker().depth, 2);
    await app.set(0);
    assert.equal(app.marker(), null);
  } finally { await app.close(); }
});
