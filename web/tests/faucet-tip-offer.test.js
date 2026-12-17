import assert from "node:assert/strict";
import test from "node:test";
import { setTimeout as delay } from "node:timers/promises";
import { build } from "esbuild";
import { JSDOM, VirtualConsole } from "jsdom";

// The faucet's opt-in (web/README.md, The faucet): after an X sign-in a
// wallet launched, the faucet page offers to hand the names sign-in its
// return carried to the wallet app, by a link; anything else is offered
// nothing, and the code never stays in the address bar.
const address = "3c".repeat(32);
const courier = "https://dev-wallet.example/courier";
const faucet = "https://dev-faucet.example/faucet";
const pendingKey = "shielded_csv_direct_faucet_signin";
const key = "ab".repeat(32);
const code = "AbC-d_e012345678901";
// The faucet's return, labelled with the origin of the names service that
// issued the code: the faucet's own, which this page is configured with.
const service = "https://dev-faucet.example";
const names = `#names=signed_in&code=${code}&handle=Max&id=42&service=${encodeURIComponent(service)}`;
// The wallet app a launched sign-in was started for, saved with it.
const wallet = "https://dev-wallet.example";

let bundle;
async function page() {
  bundle ??= (await build({
    entryPoints: [new URL("../client/src/faucet-page.jsx", import.meta.url).pathname],
    bundle: true, write: false, jsx: "automatic", format: "iife",
    define: { "process.env.NODE_ENV": '"production"' },
    logOverride: { "module-level-directive": "silent" },
    plugins: [{
      name: "mock-claim-crypto",
      setup(builder) {
        builder.onResolve({ filter: /shielded_csv_faucet(_bg\.wasm|\.js)$/ }, ({ path }) => ({ path, namespace: "claim" }));
        builder.onLoad({ filter: /.*/, namespace: "claim" }, ({ path }) => ({
          contents: path.endsWith(".wasm") ? "export default ''" : `
            export default () => {};
            export const destination = (value) => value;
            export const token_requests = () => "blinded";
            export const finish_tokens = () => [{ day: 0, token: "claim-token" }];
          `,
        }));
      },
    }],
  })).outputFiles[0].text;
  return bundle;
}

const status = { issuer: faucet, campaign: { start: 100, days: 14 }, today: 100, providers: ["github", "x"], token_keys: [{ day: 0, key: "day-key" }] };

// The page come back from X at `url`, with the sign-in it saved before it
// left (`pending`), on a network with or without a tip service.
async function returned({ query, pending, withNames = true }) {
  const network = { faucet, courier, chain: "test", faucet_wallet_origin: new URL(courier).origin, ...(withNames ? { names: `${faucet}/names` } : {}) };
  const dom = new JSDOM(`<div id="root"></div><script id="network" type="application/json">${JSON.stringify(network)}</script>`, {
    url: `https://dev-faucet.example/${query}`, runScripts: "outside-only", virtualConsole: new VirtualConsole(), pretendToBeVisual: true,
  });
  const { window } = dom;
  window.navigator.locks = { request: async (_name, action) => action() };
  window.fetch = async (url) => {
    if (url === `${faucet}/status`) return Response.json(status);
    if (url === `${faucet}/tokens`) return Response.json({ start: 100, tokens: "signed" });
    return Response.json({ outcome: "paid" });
  };
  window.localStorage.setItem("shielded_csv_direct_faucet_keys", JSON.stringify([{ key, provider: pending.provider, at: 1 }]));
  window.sessionStorage.setItem(pendingKey, JSON.stringify({ request: address, key, ...pending }));
  window.eval(await page());
  for (let i = 0; i < 100 && !window.document.body.textContent.includes("Coins on the way"); i++) await delay(10);
  return dom;
}

test("an X sign-in a wallet launched offers the wallet the names sign-in its return carried", async () => {
  const dom = await returned({ query: `?faucet=issued&provider=x${names}`, pending: { provider: "x", launched: true, wallet } });
  try {
    const { window } = dom;
    const text = window.document.body.textContent;
    assert.match(text, /Also receive tips sent to @max here\?/);
    assert.match(text, /The tip service will know this wallet belongs to @max\./);
    const yes = [...window.document.querySelectorAll("a")].find(a => a.textContent === "Yes");
    // Labelled with the names service that issued the code, which alone
    // the wallet sends it to.
    assert.equal(yes.href, `https://dev-wallet.example/#names=signed_in&code=${code}&handle=max&id=42&service=${encodeURIComponent(service)}`);
    assert.equal(yes.target, "_blank");
    assert.match(yes.rel, /noopener/);
    assert.equal(window.location.hash, "", "the code is out of the address bar");
    assert.equal(window.location.search, "");
    // No links nothing, and the offer goes.
    [...window.document.querySelectorAll("button")].find(b => b.textContent === "No").click();
    await delay(20);
    assert.doesNotMatch(window.document.body.textContent, /Also receive tips/);
  } finally { dom.window.close(); }
});

for (const [label, options] of [
  ["a visit no wallet launched", { query: `?faucet=issued&provider=x${names}`, pending: { provider: "x" } }],
  ["a network with no tip service", { query: `?faucet=issued&provider=x${names}`, pending: { provider: "x", launched: true, wallet }, withNames: false }],
  ["a GitHub sign-in", { query: `?faucet=issued&provider=github${names}`, pending: { provider: "github", launched: true, wallet } }],
  ["a refused sign-in", { query: `?faucet=claimed${names}`, pending: { provider: "x", launched: true, wallet } }],
  // The code was issued by another names service than the one this page
  // is configured with (the faucet that handled the login is not the
  // configured registrar), or the return names none: nothing is offered,
  // so the code reaches no service.
  ["a code another names service issued", { query: `?faucet=issued&provider=x${names.replace(encodeURIComponent(service), encodeURIComponent("https://other-names.example"))}`, pending: { provider: "x", launched: true, wallet } }],
  ["a return naming no issuing names service", { query: `?faucet=issued&provider=x${names.replace(/&service=[^&]*/, "")}`, pending: { provider: "x", launched: true, wallet } }],
  // The page's wallet app changed while the user was at X: the code is
  // put in no other site's address.
  ["a sign-in started for another wallet app", { query: `?faucet=issued&provider=x${names}`, pending: { provider: "x", launched: true, wallet: "https://old-wallet.example" } }],
  ["a sign-in that saved no wallet app", { query: `?faucet=issued&provider=x${names}`, pending: { provider: "x", launched: true } }],
]) {
  test(`${label} is offered nothing, and the code is still taken out of the address bar`, async () => {
    const dom = await returned(options);
    try {
      await delay(50);
      assert.doesNotMatch(dom.window.document.body.textContent, /Also receive tips/);
      assert.equal(dom.window.location.hash, "");
    } finally { dom.window.close(); }
  });
}
