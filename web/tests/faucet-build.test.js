import assert from "node:assert/strict";
import test from "node:test";
import { build } from "esbuild";

test("the independent faucet page cannot load or create a wallet", async () => {
  const result = await build({
    entryPoints: [new URL("../client/src/faucet-page.jsx", import.meta.url).pathname],
    bundle: true, write: false, metafile: true, jsx: "automatic", format: "esm",
    logOverride: { "module-level-directive": "silent" },
  });
  const inputs = Object.keys(result.metafile.inputs);
  assert.ok(inputs.some(input => input.endsWith("faucet-tab.js")));
  assert.equal(inputs.some(input => input.includes("client-wallet") || input.includes("client/pkg/") || input.endsWith(".wasm")), false,
    "only presentation and the restricted tab bridge belong in the faucet build");
});
