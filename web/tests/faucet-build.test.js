import assert from "node:assert/strict";
import test from "node:test";
import { build } from "esbuild";

test("the independent faucet page cannot load or create a wallet", async () => {
  const result = await build({
    entryPoints: [new URL("../client/src/faucet-page.jsx", import.meta.url).pathname],
    bundle: true, splitting: true, write: false, metafile: true, jsx: "automatic", format: "esm",
    outdir: "dist", loader: { ".wasm": "file" },
    logOverride: { "module-level-directive": "silent" },
  });
  const inputs = Object.keys(result.metafile.inputs);
  assert.ok(inputs.some(input => input.endsWith("faucet-tab.js")));
  assert.ok(inputs.some(input => input.endsWith("shielded_csv_faucet_bg.wasm")));
  assert.equal(inputs.some(input => input.includes("client-wallet") || input.includes("shielded_csv_wallet")), false,
    "direct claims must use the claim-only module without linking the wallet SDK");
});
