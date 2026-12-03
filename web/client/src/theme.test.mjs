import assert from "node:assert/strict";
import test from "node:test";
import { THEME_KEY, applyTheme, readTheme, saveTheme, watchSystemTheme } from "./theme.js";

// A page with this browser's storage, its theme-color metas, and a device
// whose dark preference a test turns.
function page({ stored = {}, dark = false } = {}) {
  const values = new Map(Object.entries(stored));
  globalThis.localStorage = { getItem: key => values.get(key) ?? null, setItem: (key, value) => values.set(key, String(value)), removeItem: key => values.delete(key) };
  const classes = new Set();
  const metas = [{ content: "", attrs: new Set(["media"]), removeAttribute(name) { this.attrs.delete(name); } }];
  globalThis.document = {
    documentElement: { classList: { toggle: (name, on) => (on ? classes.add(name) : classes.delete(name)), contains: name => classes.has(name) } },
    querySelectorAll: () => metas,
  };
  const listeners = new Set();
  const query = { matches: dark, addEventListener: (_, fn) => listeners.add(fn), removeEventListener: (_, fn) => listeners.delete(fn) };
  globalThis.matchMedia = () => query;
  return {
    values, metas, listeners, dark: () => classes.has("dark"),
    turn(on) { query.matches = on; for (const fn of listeners) fn(); },
  };
}

test("theme: an unset or unknown choice reads as System, and unreadable storage too", () => {
  page();
  assert.equal(readTheme(), "system");
  page({ stored: { [THEME_KEY]: "dark" } });
  assert.equal(readTheme(), "dark");
  page({ stored: { [THEME_KEY]: "sepia" } });
  assert.equal(readTheme(), "system");
  globalThis.localStorage = { getItem() { throw new Error("blocked"); } };
  assert.equal(readTheme(), "system");
});

test("theme: Light and Dark are kept and applied, System is kept as nothing and follows the device", () => {
  const view = page({ dark: true });
  saveTheme("light");
  assert.equal(view.values.get(THEME_KEY), "light");
  assert.equal(view.dark(), false);
  assert.equal(view.metas[0].content, "#ffffff", "the browser bar's colour");
  assert.ok(!view.metas[0].attrs.has("media"), "one colour, not the device's");
  saveTheme("dark");
  assert.equal(view.values.get(THEME_KEY), "dark");
  assert.equal(view.dark(), true);
  assert.equal(view.metas[0].content, "#000000");
  saveTheme("system");
  assert.ok(!view.values.has(THEME_KEY), "System removes the choice");
  assert.equal(view.dark(), true, "the device is dark");
});

test("theme: watching applies the choice now and, under System only, the device switching", () => {
  const view = page();
  const stop = watchSystemTheme();
  assert.equal(view.dark(), false);
  view.turn(true);
  assert.equal(view.dark(), true, "System follows the device");
  saveTheme("light");
  view.turn(true);
  assert.equal(view.dark(), false, "a choice of Light stays light");
  stop();
  assert.equal(view.listeners.size, 0, "stopped watching");
  applyTheme("dark");
  assert.equal(view.dark(), true);
});
