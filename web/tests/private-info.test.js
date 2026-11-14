import assert from "node:assert/strict";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import path from "node:path";
import test from "node:test";
import * as esbuild from "esbuild";
import React from "react";
import { renderToStaticMarkup } from "react-dom/server";

// Find out more's account of a proof, over the public values of a real one
// (written by private-login's test that made and verified it).
test("Find out more shows what a real proof says in public, and saves it as the verifier reads it", async (t) => {
  // Beside the tests, so the bundle finds this package's react.
  const dir = await mkdtemp(path.join(import.meta.dirname, ".private-info-"));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const out = path.join(dir, "private-info.mjs");
  await esbuild.build({ entryPoints: [new URL("../client/src/private-info.jsx", import.meta.url).pathname], bundle: true, format: "esm",
    platform: "node", packages: "external", jsx: "automatic", outfile: out, logOverride: { "module-level-directive": "silent" } });
  const { ProofValues, proofFile } = await import(out);
  const fixture = JSON.parse(await readFile(new URL("../../private-login/test/public-inputs.fixture.json", import.meta.url)));
  const proved = { proof: "cHJvb2Y=", public_inputs: fixture.public_inputs };

  const html = renderToStaticMarkup(React.createElement(ProofValues, { proved }));
  for (const label of ["Signed by Google&#x27;s key", "For this faucet&#x27;s app", "One-time number", "Account tag"]) assert.match(html, new RegExp(label));
  // The client and nonce as text, shortened; nothing else of the token.
  assert.ok(html.includes(`${fixture.aud.slice(0, 10)}…${fixture.aud.slice(-8)}`));
  assert.ok(html.includes(`${fixture.nonce.slice(0, 10)}…${fixture.nonce.slice(-8)}`));
  assert.ok(html.includes(`…${fixture.public_inputs.at(-1).slice(-8)}`));
  // Values that are not a proof's show nothing.
  assert.equal(renderToStaticMarkup(React.createElement(ProofValues, { proved: { proof: "", public_inputs: ["0x01"] } })), "");

  assert.deepEqual(JSON.parse(proofFile(proved)), { circuit: "google_login", proof: "cHJvb2Y=", public_inputs: fixture.public_inputs });
});
