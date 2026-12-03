import assert from "node:assert/strict";
import test from "node:test";
import { JSDOM } from "jsdom";
import React, { act, useRef, useState } from "react";
import { useKeypadKeyboard } from "./use-keypad-keyboard.js";

const dom = new JSDOM("<body></body>", { url: "https://wallet.test" });
globalThis.window = dom.window;
globalThis.document = dom.window.document;
globalThis.IS_REACT_ACT_ENVIRONMENT = true;
const { createRoot } = await import("react-dom/client");

async function harness({ decimal = false } = {}) {
  const host = document.createElement("div");
  document.body.append(host);
  const root = createRoot(host);
  const presses = [];
  function Pad({ name, leaving = false }) {
    const ref = useRef(null);
    const [value, setValue] = useState("");
    useKeypadKeyboard(ref, (key) => {
      presses.push([name, key]);
      setValue(key === "del" ? value.slice(0, -1) : value + key);
    }, decimal);
    return React.createElement("section", { inert: leaving },
      React.createElement("div", { ref, "data-pad": name }, value),
      React.createElement("button", null, "1"));
  }
  const render = async (leaving = false) => {
    await act(() => root.render(React.createElement(React.Fragment, null,
      React.createElement(Pad, { name: "send", leaving }),
      leaving && React.createElement(Pad, { name: "request" }))));
  };
  await render();
  return {
    host, presses, render,
    async key(key, options = {}, target = document.body) {
      const event = new dom.window.KeyboardEvent("keydown", { key, bubbles: true, cancelable: true, ...options });
      await act(() => target.dispatchEvent(event));
      return event.defaultPrevented;
    },
    value(name = "send") { return host.querySelector(`[data-pad="${name}"]`).textContent; },
    async close() {
      await act(() => root.unmount());
      host.remove();
    },
  };
}

test("physical digits and deletion update the pad after each render", async () => {
  const app = await harness();
  try {
    for (const key of "1234567890") assert.equal(await app.key(key), true);
    assert.equal(app.value(), "1234567890");
    assert.equal(await app.key("Backspace"), true);
    assert.equal(await app.key("Delete"), true);
    assert.equal(app.value(), "12345678");
    // Numpad digits and a focused keypad button work too.
    await app.key("9", { code: "Numpad9", location: 3 }, app.host.querySelector("button"));
    await app.key("9", { repeat: true });
    assert.equal(app.value(), "1234567899");
    assert.equal(app.presses.length, 14);
  } finally { await app.close(); }
});

test("fields, editable descendants and menus keep typing to themselves", async () => {
  const app = await harness();
  try {
    for (const markup of [
      '<input aria-label="Request or address">',
      '<textarea aria-label="Message"></textarea>',
      '<select><option>1</option></select>',
      '<div contenteditable="true"><span>Contact name</span></div>',
      '<div role="textbox"><span>Words</span></div>',
      '<div role="combobox"><span>Courier</span></div>',
      '<div role="menu"><button>1</button></div>',
    ]) {
      const field = document.createElement("div");
      field.innerHTML = markup;
      app.host.append(field);
      const target = field.firstElementChild.firstElementChild ?? field.firstElementChild;
      assert.equal(await app.key("1", {}, target), false, markup);
      assert.equal(await app.key("Backspace", {}, target), false, markup);
      field.remove();
    }
    assert.equal(app.value(), "");
  } finally { await app.close(); }
});

test("shortcuts, composition, handled events and confirmation keys stay untouched", async () => {
  const app = await harness();
  try {
    for (const modifier of ["ctrlKey", "metaKey", "altKey", "shiftKey", "isComposing"]) {
      assert.equal(await app.key("1", { [modifier]: true }), false);
      assert.equal(await app.key("Backspace", { [modifier]: true }), false);
    }
    for (const key of ["Enter", " ", "Tab", "Escape", ".", "-", "ArrowLeft"]) {
      assert.equal(await app.key(key), false);
    }
    const handled = (event) => event.preventDefault();
    app.host.addEventListener("keydown", handled);
    await app.key("1", {}, app.host);
    app.host.removeEventListener("keydown", handled);
    assert.deepEqual(app.presses, []);
  } finally { await app.close(); }
});

// In dollars a point is typed with "." or ",", as keyboards type it.
test("a pad in dollars takes a decimal point from . or ,", async () => {
  const app = await harness({ decimal: true });
  try {
    await app.key("1");
    assert.equal(await app.key(","), true);
    await app.key("5");
    assert.equal(await app.key("."), true);
    assert.equal(app.value(), "1.5.", "the pad decides what a second point does");
    assert.deepEqual(app.presses.map(([, key]) => key), ["1", ".", "5", "."]);
  } finally { await app.close(); }
});

test("only the incoming pad responds while the previous pane animates out", async () => {
  const app = await harness();
  try {
    await app.key("4");
    await app.render(true);
    await app.key("2");
    assert.equal(app.value("send"), "4");
    assert.equal(app.value("request"), "2");
    assert.deepEqual(app.presses, [["send", "4"], ["request", "2"]]);
  } finally { await app.close(); }
});

test("modal and hidden panes cannot receive amount keystrokes", async () => {
  const app = await harness();
  try {
    const modal = document.createElement("div");
    modal.setAttribute("aria-modal", "true");
    document.body.append(modal);
    try { assert.equal(await app.key("1"), false); }
    finally { modal.remove(); }
    app.host.setAttribute("aria-hidden", "true");
    assert.equal(await app.key("2"), false);
    app.host.removeAttribute("aria-hidden");
    app.host.setAttribute("inert", "");
    assert.equal(await app.key("3"), false);
    app.host.removeAttribute("inert");
    await app.key("4");
    assert.equal(app.value(), "4");
  } finally { await app.close(); }
});

test("closing the pad removes its keyboard listener", async () => {
  const app = await harness();
  await app.close();
  assert.equal(await app.key("1"), false);
  assert.deepEqual(app.presses, []);
});
