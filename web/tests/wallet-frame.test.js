// The wallet's frame (shell.jsx's WalletFrame), rendered as the page has it.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";
import { transformSync } from "esbuild";
import { JSDOM } from "jsdom";
import React from "react";
import { renderToStaticMarkup } from "react-dom/server";

const code = transformSync(readFileSync(new URL("../client/src/shell.jsx", import.meta.url), "utf8"), {
  loader: "jsx", format: "cjs", jsxFactory: "h", jsxFragment: "React.Fragment",
}).code;
const wrapper = ({ children }) => React.createElement(React.Fragment, null, children);
const element = tag => ({ children, className }) => React.createElement(tag, { className }, children);
const context = {
  module: { exports: {} }, h: React.createElement, React,
  require(name) {
    if (name === "react") return React;
    if (name === "motion/react") return { AnimatePresence: wrapper, motion: new Proxy({}, { get: (_, tag) => element(tag) }) };
    if (name.includes("press-depth")) return { PressDepth: ({ children, className }) => React.createElement("button", { className }, children) };
    if (name.includes("segmented-control")) return { SegmentedControl: () => null };
    if (name === "./motion.jsx") return { Fade: wrapper, Swap: wrapper, IN: {}, SPRING: {} };
    return { HoldToConfirm: wrapper, ValueFlash: wrapper };
  },
};
vm.runInNewContext(code, context);
const { WalletFrame } = context.module.exports;

// jsdom applies no media queries: what is checked is the class Tailwind's
// pointer-coarse variant hides by.
test("the Explorer link's row under the tab bar is hidden on a touch screen (a coarse pointer)", () => {
  const page = new JSDOM(renderToStaticMarkup(React.createElement(WalletFrame, { tab: "activity", onSelect() {} }))).window.document;
  const link = [...page.querySelectorAll("button")].find(button => button.textContent === "Explorer");
  assert.ok(link, "the Explorer link");
  assert.ok(link.parentElement.classList.contains("pointer-coarse:hidden"), "its row hides where the pointer is coarse");
});
