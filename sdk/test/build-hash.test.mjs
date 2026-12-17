import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import { moduleHash } from "../dist/engine.js";
import { glue, temp, wasm } from "./source.mjs";

// The SDK's hash of a build must name the directory the web build publishes
// it in (web/build.mjs) and the one a deploy keeps it under
// (deploy/keep-sdk-builds.sh), or a pinned load asks for a directory the
// host never had.

test("a build's hash is the SHA-256 of its files' own SHA-256s, as the host names its directory", async () => {
  const bytes = (text) => new TextEncoder().encode(text);
  // Worked out with `{ sha256sum <glue | cut -c1-64; sha256sum <wasm | cut -c1-64; } | sha256sum`.
  assert.equal(await moduleHash(bytes("glue"), bytes("wasm")), "4a75f2309de79bbebfa71eaf7d9a74a5bcaa32a169c43374c84632aa96508bfe");
  // Bytes moved from one file to the other make another build.
  assert.notEqual(await moduleHash(bytes("gluew"), bytes("asm")), await moduleHash(bytes("glue"), bytes("wasm")));
});

test("the hash of the real module agrees with the deploy's check of a kept build", async (t) => {
  const sum = ["sha256sum", "shasum"].find((tool) => {
    try {
      execFileSync("sh", ["-c", `command -v ${tool}`]);
      return true;
    } catch {
      return false;
    }
  });
  if (!sum) return t.skip("no sha256sum or shasum here");
  const dir = temp();
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  fs.writeFileSync(path.join(dir, "shielded_csv_wallet.js"), glue);
  fs.writeFileSync(path.join(dir, "shielded_csv_wallet_bg.wasm"), wasm);
  const tool = sum === "shasum" ? "shasum -a 256" : "sha256sum";
  // The deploy's own pipeline (keep-sdk-builds.sh), run on the two files.
  const deploy = execFileSync("sh", ["-c", `{ ${tool} <shielded_csv_wallet.js | cut -c1-64; ${tool} <shielded_csv_wallet_bg.wasm | cut -c1-64; } | ${tool} | cut -c1-64`], { cwd: dir, encoding: "utf8" }).trim();
  assert.equal(await moduleHash(glue, wasm), deploy);
});

test("the hash of a published build names its directory in the web build's manifest", async (t) => {
  // Present after `node build.mjs` in web/; the build is not run here.
  const sdk = new URL("../../web/dist/sdk/", import.meta.url);
  if (!fs.existsSync(new URL("manifest.json", sdk))) return t.skip("web/dist/sdk is not built");
  const manifest = JSON.parse(fs.readFileSync(new URL("manifest.json", sdk), "utf8"));
  const hash = await moduleHash(fs.readFileSync(new URL(manifest.glue, sdk)), fs.readFileSync(new URL(manifest.wasm, sdk)));
  assert.equal(manifest.glue, `${hash.slice(0, 16)}/shielded_csv_wallet.js`);
  assert.equal(manifest.wasm, `${hash.slice(0, 16)}/shielded_csv_wallet_bg.wasm`);
});
