import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import test from "node:test";
import { build } from "esbuild";
import { JSDOM } from "jsdom";
import React, { act } from "react";

const dom = new JSDOM("<body></body>", { url: "https://wallet.test" });
globalThis.window = dom.window;
globalThis.document = dom.window.document;
globalThis.IS_REACT_ACT_ENVIRONMENT = true;
const { createRoot } = await import("react-dom/client");
const require = createRequire(import.meta.url);
// The real Login with the real word grid; only the interior controls, the
// motion wrappers and the shell are stood in for.
const stubs = {
  name: "stubs",
  setup(build) {
    build.onResolve({ filter: /(press-depth|floating-label|motion\.jsx|shell\.jsx)$/ }, args => ({ path: args.path, namespace: "stub" }));
    build.onLoad({ filter: /.*/, namespace: "stub" }, args => ({
      loader: "js",
      contents: args.path.includes("press-depth") ? `const React = require("react"); exports.PressDepth = ({ children, onClick, disabled }) => React.createElement("button", { onClick, disabled }, children);`
        : args.path.includes("floating-label") ? `const React = require("react"); exports.FloatingLabelInput = ({ label, value, onChange, inputRef }) => React.createElement("input", { "aria-label": label, value, ref: inputRef, onChange: event => onChange(event.target.value) });`
        : args.path.includes("motion") ? `const React = require("react"); exports.Swap = ({ children }) => React.createElement("span", null, children);`
        : `exports.pickFile = async () => null;`,
    }));
  },
};
const code = (await build({
  entryPoints: [fileURLToPath(new URL("../client/src/login.jsx", import.meta.url))], bundle: true, write: false, format: "cjs",
  jsx: "automatic", external: ["react", "react-dom", "react/jsx-runtime"], plugins: [stubs],
})).outputFiles[0].text;
const module = { exports: {} };
new Function("require", "module", "exports", code)(require, module, module.exports);
const { Login } = module.exports;

test("the initial page explains blocked website storage before offering Create", () => {
  const html = readFileSync(new URL("../client/index.html", import.meta.url), "utf8")
    .replace("{{network}}", "{}")
    .replace("{{prerendered}}", "<button>Create new wallet</button>")
    .replace(/{{\w+}}/g, "");
  const page = new JSDOM(html, {
    url: "https://wallet.test",
    runScripts: "dangerously",
    beforeParse(window) {
      Object.defineProperty(window, "localStorage", {
        get() { throw new window.DOMException("Blocked", "SecurityError"); },
      });
    },
  });
  try {
    const root = page.window.document.getElementById("root");
    assert.match(root.querySelector('[role="alert"]').textContent, /Browser storage is blocked/);
    assert.equal(root.querySelector("button").textContent, "Reload wallet");
  } finally { page.window.close(); }
});

test("the initial page explains turned-off WebAssembly before offering Create", () => {
  const html = readFileSync(new URL("../client/index.html", import.meta.url), "utf8")
    .replace("{{network}}", "{}")
    .replace("{{prerendered}}", "<button>Create new wallet</button>")
    .replace(/{{\w+}}/g, "");
  const page = new JSDOM(html, {
    url: "https://wallet.test",
    runScripts: "dangerously",
    beforeParse(window) {
      delete window.WebAssembly;
    },
  });
  try {
    const root = page.window.document.getElementById("root");
    assert.match(root.querySelector('[role="alert"]').textContent, /WebAssembly.*Lockdown Mode/);
    assert.equal(root.querySelector("button").textContent, "Reload wallet");
  } finally { page.window.close(); }
});

// The initial page whose app fails to load with `error` (standing in for
// the bundle's `import`), as its message shows once the failure is in.
async function startupFailure(error) {
  const html = readFileSync(new URL("../client/index.html", import.meta.url), "utf8")
    .replace("{{network}}", "{}")
    .replace("{{prerendered}}", "<button>Create new wallet</button>")
    .replace('import("{{js}}")', "window.__loadApp()")
    .replace(/{{\w+}}/g, "");
  assert.match(html, /window\.__loadApp\(\)/);
  const page = new JSDOM(html, {
    url: "https://wallet.test",
    runScripts: "dangerously",
    beforeParse(window) {
      window.WebAssembly = {};
      window.__loadApp = () => Promise.reject(error(window));
    },
  });
  try {
    await new Promise(resolve => setTimeout(resolve, 0));
    const root = page.window.document.getElementById("root");
    assert.equal(root.querySelector("button").textContent, "Reload wallet");
    return root.querySelector('[role="alert"]').textContent;
  } finally { page.window.close(); }
}

test("the initial page says storage is blocked only for a failure the app marks as blocked storage", async () => {
  assert.match(
    await startupFailure(() => Object.assign(new Error("Browser storage is blocked"), { name: "WalletStorageBlocked" })),
    /Browser storage is blocked/,
  );
  // Safari throws a SecurityError for a history change too, storage or not.
  assert.equal(
    await startupFailure(window => new window.DOMException("The operation is insecure.", "SecurityError")),
    "Could not load the wallet. Reload to try again, or open the wallet in another browser if it keeps failing.",
  );
  assert.equal(await startupFailure(() => new TypeError("Failed to fetch dynamically imported module")), "Could not load the wallet. Reload to try again, or open the wallet in another browser if it keeps failing.");
});

// The initial page whose app fails to load, with `probe` answering its
// question to the server: what it shows, the files it asked for, and the
// reloads it scheduled, as { ms, run }, `reloads()` counting those done.
async function startupProbe(probe, error = new TypeError("Failed to fetch dynamically imported module")) {
  const html = readFileSync(new URL("../client/index.html", import.meta.url), "utf8")
    .replace("{{network}}", "{}")
    .replace("{{prerendered}}", "<button>Create new wallet</button>")
    .replace('import("{{js}}")', "window.__loadApp()")
    .replace("setTimeout(function () { location.reload(); }", "setTimeout(function () { window.__reload(); }")
    .replace(/{{\w+}}/g, "");
  assert.match(html, /window\.__loadApp\(\)/);
  assert.match(html, /window\.__reload\(\)/);
  const asked = [], timers = [];
  let reloads = 0;
  const page = new JSDOM(html, {
    url: "https://wallet.test",
    runScripts: "dangerously",
    beforeParse(window) {
      window.WebAssembly = {};
      window.__loadApp = () => Promise.reject(error);
      window.__reload = () => { reloads++; };
      window.setTimeout = (run, ms) => { timers.push({ run, ms }); };
      window.fetch = async (url, options) => { asked.push([url, options?.cache]); return probe(); };
    },
  });
  try {
    await new Promise(resolve => setTimeout(resolve, 0));
    const root = page.window.document.getElementById("root");
    assert.equal(root.querySelectorAll('[role="alert"]').length, 1);
    return { text: root.querySelector('[role="alert"]').textContent, asked, timers, reloads: () => reloads };
  } finally { page.window.close(); }
}

test("the initial page waits and reloads when the server is refusing this client for now", async () => {
  const busy = after => () => new Response("{}", { status: 429, headers: after === undefined ? {} : { "Retry-After": after } });
  for (const [after, seconds, words] of [
    ["7", 7, "7 seconds"], ["1", 1, "1 second"], ["0", 1, "1 second"], ["3600", 60, "60 seconds"],
    [undefined, 5, "5 seconds"], ["Wed, 21 Oct 2026 07:28:00 GMT", 5, "5 seconds"],
  ]) {
    const { text, asked, timers, reloads } = await startupProbe(busy(after));
    assert.equal(text, `The wallet is busy. Trying again in ${words}.`);
    assert.deepEqual(asked, [["/network.json", "no-store"]]);
    assert.deepEqual(timers.map(({ ms }) => ms), [seconds * 1000]);
    assert.equal(reloads(), 0, "not before the wait is over");
    timers[0].run();
    assert.equal(reloads(), 1);
  }
});

test("the initial page keeps the plain failure when the server is not refusing this client", async () => {
  for (const probe of [
    () => new Response("{}"),
    () => new Response("{}", { status: 503, headers: { "Retry-After": "7" } }),
    () => { throw new TypeError("Failed to fetch"); },
  ]) {
    const { text, timers } = await startupProbe(probe);
    assert.equal(text, "Could not load the wallet. Reload to try again, or open the wallet in another browser if it keeps failing.");
    assert.equal(timers.length, 0);
  }
  const blocked = await startupProbe(() => new Response("{}", { status: 429 }), Object.assign(new Error(), { name: "WalletStorageBlocked" }));
  assert.match(blocked.text, /Browser storage is blocked/);
  assert.equal(blocked.asked.length, 0, "blocked storage is not a server's refusal");
});

test("Login: I already have a wallet puts the focused word grid in place of the two buttons, and Cancel brings them back", async () => {
  const host = document.createElement("div"); document.body.append(host);
  const root = createRoot(host);
  const button = text => [...host.querySelectorAll("button")].find(b => b.textContent === text);
  const click = async text => { assert.ok(button(text), `button ${text}`); await act(async () => { button(text).click(); }); };
  try {
    await act(async () => { root.render(React.createElement(Login, { onCreate: async () => null, onRestore: async () => {} })); });
    assert.ok(button("Create new wallet") && button("I already have a wallet"));
    assert.equal(host.querySelector("input"), null);
    await click("I already have a wallet");
    assert.equal(host.querySelectorAll("input").length, 12, "the grid for the 12 words");
    assert.equal(document.activeElement, host.querySelector('input[aria-label="Word 1"]'), "the first word is focused in the tap");
    assert.equal(button("Create new wallet"), undefined, "in place of the buttons");
    assert.equal(button("I already have a wallet"), undefined);
    assert.equal(button("Restore").disabled, true);
    await click("Cancel");
    assert.equal(host.querySelector("input"), null);
    assert.ok(button("Create new wallet") && button("I already have a wallet"), "the buttons again");
  } finally { await act(async () => root.unmount()); host.remove(); }
});

test("Login: Report an issue sits at the foot of the start and restore views, below any error, only where reports are taken", async () => {
  const host = document.createElement("div"); document.body.append(host);
  let root = createRoot(host);
  const button = text => [...host.querySelectorAll("button")].find(b => b.textContent === text);
  const opened = [];
  try {
    await act(async () => { root.render(React.createElement(Login, { onCreate: async () => null, onRestore: async () => {} })); });
    assert.equal(button("Report an issue"), undefined, "no link without onReport (no `report` in network.json, or the prerender)");
    await act(async () => root.unmount());
    root = createRoot(host);
    await act(async () => { root.render(React.createElement(Login, { error: "Could not create the wallet", onCreate: async () => null, onRestore: async () => {}, onReport: screen => opened.push(screen) })); });
    const main = host.querySelector("main");
    assert.equal(main.lastElementChild, button("Report an issue"), "last in the card, below the error");
    assert.ok(main.querySelector("p.text-red-600"), "the error is shown above it");
    assert.match(button("Report an issue").className, /text-\[12px\]/);
    assert.match(button("Report an issue").className, /opacity-/);
    await act(async () => { button("Report an issue").click(); });
    await act(async () => { button("I already have a wallet").click(); });
    assert.equal(main.lastElementChild, button("Report an issue"), "still last in the restore view");
    await act(async () => { button("Report an issue").click(); });
    assert.deepEqual(opened, ["login", "restore"]);
  } finally { await act(async () => root.unmount()); host.remove(); }
});

test("Login shows a wallet opening error even if it stayed mounted during Create", async () => {
  const host = document.createElement("div"); document.body.append(host);
  const root = createRoot(host);
  const onCreate = async () => null;
  const render = (error, errorKey = 0) => act(async () => { root.render(React.createElement(Login, { error, errorKey, onCreate })); });
  const failure = "Could not read the saved wallet. Try again.";
  try {
    await render("");
    const create = host.querySelector("button");
    for (let attempt = 0; attempt < 2; attempt++) {
      await act(async () => { create.click(); });
      await render(failure, attempt + 1);
      assert.match(host.textContent, /Could not read the saved wallet/);
      assert.equal(host.querySelector("button"), create);
      await render("", attempt + 10);
      assert.doesNotMatch(host.textContent, /Could not read the saved wallet/);
    }
  } finally { await act(async () => root.unmount()); host.remove(); }
});

test("Login shows a repeated wallet opening error with the same message when it stayed mounted during Create", async () => {
  const host = document.createElement("div"); document.body.append(host);
  const root = createRoot(host);
  const onCreate = async () => null;
  const render = (error, errorKey) => act(async () => { root.render(React.createElement(Login, { error, errorKey, onCreate })); });
  const failure = "Browser storage is blocked. Check your browser’s cookie and website data settings, or open the wallet in another browser.";
  try {
    await render("", 0);
    const create = host.querySelector("button");
    await act(async () => { create.click(); });
    await render(failure, 1);
    assert.match(host.textContent, /Browser storage is blocked/);
    // A second Create clears Login's local error while App batches clearing
    // loginError and switching to wallet, so an exiting Login may never
    // observe an empty error prop before the same failure returns.
    await act(async () => { create.click(); });
    assert.doesNotMatch(host.textContent, /Browser storage is blocked/);
    await render(failure, 3);
    assert.match(host.textContent, /Browser storage is blocked/);
    assert.equal(host.querySelector("button"), create);
  } finally { await act(async () => root.unmount()); host.remove(); }
});

test("mainnet shows the demo funding limits before wallet creation", async () => {
  const container = document.createElement("div");
  const root = createRoot(container);
  try {
    for (const mainnet of [true, false]) {
      await act(async () => { root.render(React.createElement(Login, { mainnet })); });
      assert.equal(container.textContent.includes("Demo coins have no BTC backing"), mainnet);
      assert.equal(container.textContent.includes("operator’s remaining funds"), mainnet);
      assert.match(container.textContent, /Create new wallet/);
    }
  } finally { await act(async () => root.unmount()); }
});
