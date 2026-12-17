// What the web build publishes under sdk/, made here from the wallet module
// built from this checkout (scripts/build-wasm.sh web/client/pkg): a
// manifest, and the module's two files in a directory named by their hash.
import { execFile } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

const pkg = new URL("../../web/client/pkg/", import.meta.url);
export const glue = fs.readFileSync(new URL("shielded_csv_wallet.js", pkg));
export const wasm = fs.readFileSync(new URL("shielded_csv_wallet_bg.wasm", pkg));
// As web/build.mjs names the build: the SHA-256 of the two files' own SHA-256s, in hex, each followed by a newline.
const sha256 = (bytes) => crypto.createHash("sha256").update(bytes).digest("hex");
export const buildHash = (glue, wasm) => sha256(`${sha256(glue)}\n${sha256(wasm)}\n`);
export const hash = buildHash(glue, wasm);

// No call of these tests reaches it: wallets are made and opened offline.
export const network = { publisher: "http://publisher.invalid", chain: "local", publisher_key: "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5", uniqueness_window: 200, max_anchor_age: 100 };

export const temp = () => fs.mkdtempSync(path.join(os.tmpdir(), "wallet-sdk-test-"));

/** A source directory at `dir` holding `files`, under the name the real build's hash gives. */
export function source(dir, files = { glue, wasm }) {
  const build = hash.slice(0, 16);
  fs.mkdirSync(path.join(dir, build), { recursive: true });
  fs.writeFileSync(path.join(dir, build, "shielded_csv_wallet.js"), files.glue);
  fs.writeFileSync(path.join(dir, build, "shielded_csv_wallet_bg.wasm"), files.wasm);
  fs.writeFileSync(path.join(dir, "manifest.json"), JSON.stringify({ glue: `${build}/shielded_csv_wallet.js`, wasm: `${build}/shielded_csv_wallet_bg.wasm`, network }));
  return dir;
}

/**
 * Run `action` of child.mjs in a process of its own, as another server on the
 * same directory would; resolves with what it prints. `fileLimit` caps, in
 * KiB, the size of any file it writes (bash's `ulimit -f`).
 */
export function child(action, args, { fileLimit } = {}) {
  const script = new URL("child.mjs", import.meta.url).pathname;
  const [command, argv] =
    fileLimit === undefined
      ? [process.execPath, [script, action, JSON.stringify(args)]]
      : ["bash", ["-c", `ulimit -f ${fileLimit} && exec "$0" "$@"`, process.execPath, script, action, JSON.stringify(args)]];
  return new Promise((resolve, reject) => {
    execFile(command, argv, (error, stdout, stderr) => {
      if (error) reject(new Error(`${action} failed: ${error.message}\n${stderr}`));
      else resolve(JSON.parse(stdout.trim().split("\n").at(-1)));
    });
  });
}
