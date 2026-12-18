import assert from "node:assert/strict";
import test from "node:test";
import { setTimeout as delay } from "node:timers/promises";
import { build } from "esbuild";
import { JSDOM } from "jsdom";

test("a sent payment highlights its record and copies a single searchable witness substring", async (t) => {
  // The fourth record crosses the reveal's 520-byte push boundary.
  const sigils = ["11", "22", "33", "44"].map(byte => ({
    nullifier: byte.repeat(32), pubkey: byte.repeat(31) + "ab", commitment: "cd".repeat(32),
    nonce: "ef".repeat(32), tag: "ab".repeat(16),
  }));
  const record = s => s.pubkey + s.commitment + s.nonce + s.tag;
  const anchor = "01" + "00".repeat(7);
  const body = "00".repeat(128) + anchor + "04" + sigils.map(record).join("");
  const prefix = "20" + "ff".repeat(32) + "ac006305676c6173734d0802";
  const witness = prefix + body.slice(0, 1040) + "41" + body.slice(1040) + "68";
  const bundle = {
    kind: "bundle", carrier: "witness", witness_hex: witness, witness_index: 1, bytes: witness.length / 2,
    publisher: "00".repeat(32), signature: "00".repeat(64), response: "00".repeat(32),
    groups: [{ anchor, count: 4, sigils }],
    framing: [{ kind: "data", offset: prefix.length / 2, bytes: 520 }, { kind: "data", offset: prefix.length / 2 + 521, bytes: 65 }],
  };
  const mine = sigils[3].nullifier;
  const dom = new JSDOM('<script id="network">{"explorer_api":"/api"}</script><div id="root"></div>', {
    url: `https://wallet.test/explorer#${mine}`, runScripts: "outside-only", pretendToBeVisual: true,
  });
  t.after(() => dom.window.close());
  const { window } = dom;
  window.ResizeObserver = class { observe() {} disconnect() {} };
  window.matchMedia = () => ({ matches: false, addListener() {}, addEventListener() {}, removeEventListener() {} });
  const transfers = [sigils[0], sigils[3]].map(s => ({ direction: "OUTGOING", nullifier: s.nullifier }));
  window.localStorage.setItem("glass_app_cache", JSON.stringify({ transfers }));
  let copied;
  window.navigator.clipboard = { writeText: async value => { copied = value; } };
  const responses = {
    "/api/status": { sequencing: "l1" }, "/api/pending": { queued: [] },
    "/api/blocks?limit=20": [{ number: 1, height: 10, root: "root", txs: [{ txid: "tx", nullifiers: sigils.map(s => s.nullifier) }] }],
    "/api/bundle/tx": bundle,
  };
  window.fetch = async path => Response.json(responses[path]);
  const built = await build({
    entryPoints: [new URL("../client/src/explorer.jsx", import.meta.url).pathname],
    bundle: true, write: false, jsx: "automatic", format: "iife",
    define: { "process.env.NODE_ENV": '"production"' }, logOverride: { "module-level-directive": "silent" },
  });
  window.eval(built.outputFiles[0].text);
  async function until(read, message) {
    for (let i = 0; i < 250; i++) {
      const result = read();
      if (result) return result;
      await delay(20);
    }
    assert.fail(message);
  }
  const view = () => window.document.querySelector('[aria-label="Raw witness"]');
  await until(view, "the wallet link opens its witness excerpt");
  assert.match(view().textContent, /Input 0 · Witness item 2/);
  const marks = [...view().querySelectorAll("mark")].map(mark => mark.textContent);
  assert.equal(marks.length, 2);
  assert.equal(marks.join(""), record(sigils[3]));
  view().querySelector('button[aria-label="Copy witness hex"]').click();
  assert.equal(copied, marks.join("41"), "the raw witness includes the second push's length byte");
  assert.ok(witness.includes(copied));

  // Opening the same transaction from the block list highlights both wallet records.
  const buttons = () => [...window.document.querySelectorAll("button")];
  buttons().find(button => button.textContent === "Landed").click();
  const block = await until(() => buttons().find(button => button.textContent.includes("DA block 10")), "block list");
  block.click();
  const copies = () => [...window.document.querySelectorAll('button[aria-label="Copy witness hex"]')];
  await until(() => copies().length === 2, "both wallet matches in the block");
  copies()[0].click();
  assert.equal(copied, record(sigils[0]));
});
