// Build the web app into dist/: one bundle of the app and the wasm wallet
// glue, the wasm, and an index.html that preloads them and carries the
// Tailwind stylesheet and client/network.json inline; and the block explorer,
// explorer.html over its own bundle, sharing chunks with the app. Files under
// dist/assets/ are named by their content hash, so the server lets browsers
// keep them for good; every text and wasm file also gets .br and .gz siblings
// for the server to send instead.
import * as esbuild from "esbuild";
import { execFileSync } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import zlib from "node:zlib";

const networkDescription = JSON.parse(fs.readFileSync("client/network.json", "utf8"));
const morpsKey = networkDescription.morps_key;
if (typeof morpsKey !== "string" || !/^[0-9a-f]{64}$/.test(morpsKey)) {
  throw new Error("client/network.json must pin the MORPS family in morps_key");
}
const sdkGlue = fs.readFileSync("client/pkg/glass_wallet.js");
const sdkWasm = fs.readFileSync("client/pkg/glass_wallet_bg.wasm");
for (const [name, glue, wasm] of [
  ["wallet", sdkGlue, sdkWasm],
  ["faucet", fs.readFileSync("client/pkg/glass_faucet.js"), fs.readFileSync("client/pkg/glass_faucet_bg.wasm")],
]) {
  const exports = WebAssembly.Module.exports(await WebAssembly.compile(wasm));
  if (exports.some(({ name }) => name.endsWith("test_mock_proofs")) || glue.includes("test_mock_proofs")) {
    throw new Error(`Build the release ${name} module with scripts/build-wasm.sh before packaging the site`);
  }
}
const DIST = "dist";
const ASSETS = path.join(DIST, "assets");
const ENTRY = "client/src/main.jsx";
const EXPLORER_ENTRY = "client/src/explorer.jsx";
const FAUCET_ENTRY = "client/src/faucet-page.jsx";

fs.rmSync(DIST, { recursive: true, force: true });
fs.mkdirSync(ASSETS, { recursive: true });

// The workers, scripts of their own that the app starts by URL: the QR
// worker (client/src/qr-worker.js), and the captcha's, which carries
// altcha-lib's and hash-wasm's MIT notices.
async function buildWorker(entry, banner) {
  const worker = await esbuild.build({
    entryPoints: [entry],
    bundle: true,
    format: "iife",
    platform: "browser",
    target: "es2022",
    minify: true,
    outdir: ASSETS,
    entryNames: "[name]-[hash]",
    banner: banner && { js: banner },
    metafile: true,
  });
  return "/" + path.relative(DIST, Object.keys(worker.metafile.outputs)[0]).split(path.sep).join("/");
}
const QR_WORKER_URL = await buildWorker("client/src/qr-worker.js");
// The wallet's (wallet-worker-main.js): the wasm it loads is the page's,
// whose URL the page hands it.
const WALLET_WORKER_URL = await buildWorker("client/src/wallet-worker-main.js");
const notice = (name, file) => `/*! ${name}\n${fs.readFileSync(file, "utf8")}*/`;
const CAPTCHA_WORKER_URL = await buildWorker(
  "client/src/captcha-worker.js",
  `${notice("altcha-lib", "node_modules/altcha-lib/LICENSE.txt")}\n${notice("hash-wasm", "node_modules/hash-wasm/LICENSE")}`,
);

const { metafile } = await esbuild.build({
  entryPoints: [ENTRY, EXPLORER_ENTRY, FAUCET_ENTRY],
  bundle: true,
  splitting: true,
  format: "esm",
  platform: "browser",
  target: "es2022",
  minify: true,
  jsx: "automatic",
  loader: { ".wasm": "file" },
  outdir: ASSETS,
  publicPath: "/assets",
  entryNames: "[name]-[hash]",
  chunkNames: "[name]-[hash]",
  assetNames: "[name]-[hash]",
  define: {
    "process.env.NODE_ENV": '"production"',
    QR_WORKER_URL: JSON.stringify(QR_WORKER_URL),
    CAPTCHA_WORKER_URL: JSON.stringify(CAPTCHA_WORKER_URL),
    WALLET_WORKER_URL: JSON.stringify(WALLET_WORKER_URL),
  },
  // The interior components carry Next.js's "use client"; a bundle has no use for it.
  logOverride: { "module-level-directive": "silent" },
  metafile: true,
});
const outputs = Object.entries(metafile.outputs);
const url = (file) => "/" + path.relative(DIST, file).split(path.sep).join("/");
// An entry's script, and the modulepreload links for it and its chunks.
const entryOf = (entryPoint) => {
  const [file, out] = outputs.find(([, o]) => o.entryPoint === entryPoint);
  const preload = [file, ...out.imports.filter((i) => i.kind === "import-statement").map((i) => i.path)]
    .map((f) => `<link rel="modulepreload" href="${url(f)}">`)
    .join("\n    ");
  return { js: url(file), preload };
};
const { js, preload: modulepreload } = entryOf(ENTRY);
const wasm = url(outputs.find(([file]) => path.basename(file).startsWith("glass_wallet_bg-") && file.endsWith(".wasm"))[0]);

const cssTmp = path.join(DIST, "app.css");
execFileSync(path.join("node_modules", ".bin", "tailwindcss"), ["-i", "client/src/styles.css", "-o", cssTmp, "--minify"], {
  stdio: "inherit",
});
// Inlined: the first paint then needs no request beyond index.html.
const css = fs.readFileSync(cssTmp, "utf8");
fs.rmSync(cssTmp);

// The login screen as static HTML, shown by a first visit before any script.
const prerenderFile = path.join(DIST, "prerender.mjs");
await esbuild.build({
  stdin: {
    contents: [
      'import { renderToString } from "react-dom/server";',
      'import { Login } from "./login.jsx";',
      'import { NewWalletShell } from "./shell.jsx";',
      'import network from "../network.json";',
      "export const login = renderToString(<Login mainnet={network.chain === 'main'} onCreate={() => {}} onRestore={async () => {}} />);",
      "export const walletShell = renderToString(<NewWalletShell balance={0} />);",
    ].join("\n"),
    resolveDir: "client/src",
    loader: "jsx",
  },
  bundle: true,
  format: "esm",
  platform: "node",
  packages: "external",
  jsx: "automatic",
  outfile: prerenderFile,
  define: { "process.env.NODE_ENV": '"production"' },
  logOverride: { "module-level-directive": "silent" },
});
const { login: prerendered, walletShell } = await import(path.resolve(prerenderFile));
fs.rmSync(prerenderFile);

// Scripts run only from this origin and as the page's own inline scripts,
// named by their hashes, so an injected one does not; the wallet's wasm is
// compiled too, and no plugin or <base> can redirect what loads. As a meta
// tag, it holds wherever dist/ is served; the server's headers forbid
// framing (frame-ancestors cannot be set here).
function withCsp(html) {
  const hashes = [...html.matchAll(/<script>([\s\S]*?)<\/script>/g)].map(
    ([, body]) => ` 'sha256-${crypto.createHash("sha256").update(body).digest("base64")}'`,
  );
  return html.replace(
    "{{csp}}",
    `<meta http-equiv="Content-Security-Policy" content="script-src 'self' 'wasm-unsafe-eval'${hashes.join("")}; object-src 'none'; base-uri 'none'">`,
  );
}

const network = JSON.stringify(networkDescription).replace(/</g, "\\u003c");
const html = fs
  .readFileSync("client/index.html", "utf8")
  .replace("{{css}}", () => css)
  .replaceAll("{{js}}", js)
  .replace("{{modulepreload}}", modulepreload)
  .replaceAll("{{wasm}}", wasm)
  .replace("{{network}}", network)
  .replace("{{prerendered}}", prerendered)
  .replace("{{walletShell}}", walletShell);
fs.writeFileSync(path.join(DIST, "index.html"), withCsp(html));

const explorer = entryOf(EXPLORER_ENTRY);
fs.writeFileSync(
  path.join(DIST, "explorer.html"),
  withCsp(
    fs
      .readFileSync("client/explorer.html", "utf8")
      .replace("{{css}}", () => css)
      .replaceAll("{{js}}", explorer.js)
      .replace("{{modulepreload}}", explorer.preload)
      .replace("{{network}}", network),
  ),
);

const faucetPage = entryOf(FAUCET_ENTRY);
fs.writeFileSync(path.join(DIST, "faucet-page.html"), withCsp(
  fs.readFileSync("client/faucet-page.html", "utf8")
    .replace("{{css}}", () => css)
    .replaceAll("{{js}}", faucetPage.js)
    .replace("{{modulepreload}}", faucetPage.preload)
    .replace("{{network}}", network),
));

if (process.env.WALLET_TEST_GUIDE === "1") {
  fs.writeFileSync(path.join(DIST, "test.html"), withCsp(fs.readFileSync("client/test.html", "utf8")));
}

for (const file of ["manifest.json", "network.json"]) {
  fs.copyFileSync(path.join("client", file), path.join(DIST, file));
}

// A network whose proofs are MORPS's (network.json names its `morps_key`)
// serves its key directory at /morps-keys.bin (docs/morps.md, The prover).
// MORPS's keygen draws nothing, so the file is built here rather than kept in
// the repository: client/morps-keys.bin is reused while its family key is
// the network's, written by `glass morps keygen` otherwise, and the build
// stops on a key that is not the network's.
const keys = "client/morps-keys.bin";
const glass = (...args) =>
  execFileSync("cargo", ["run", "--quiet", "--release", "--locked", "-p", "glass-cli", "--bin", "glass", "--", "morps", ...args],
    { cwd: "..", encoding: "utf8", stdio: ["ignore", "pipe", "inherit"] }).trim();
const held = fs.existsSync(keys) ? glass("key", path.join("web", keys)) : null;
const built = held === morpsKey ? held : glass("keygen", path.join("web", keys));
if (built !== morpsKey) {
  throw new Error(`this build's MORPS key ${built} is not the network's morps_key ${morpsKey}`);
}
fs.copyFileSync(keys, path.join(DIST, "morps-keys.bin"));
fs.chmodSync(path.join(DIST, "morps-keys.bin"), 0o644);
// The wallet for other sites' pages and for servers (the wallet SDK), which
// the server lets any origin read: the wasm-bindgen pair as built, in a
// directory of sdk/ named by its content, kept by its readers for good, and
// sdk/manifest.json, which names that pair and carries this network's
// description. The manifest is the one name that stays the same, so whoever
// reads it loads a glue and a wasm of one build, whatever is deployed between
// its requests. The wasm follows below. The directory's name is the first 16
// hex digits of the SHA-256 of the two files' own SHA-256s, in hex, glue then
// wasm, each followed by a newline: each file is bound whole, so no bytes can
// move from one to the other under the same name. A deploy checks the builds
// it keeps against it (deploy/keep-sdk-builds.sh).
const sha256 = (bytes) => crypto.createHash("sha256").update(bytes).digest("hex");
const sdkPair = sha256(`${sha256(sdkGlue)}\n${sha256(sdkWasm)}\n`).slice(0, 16);
fs.mkdirSync(path.join(DIST, "sdk", sdkPair), { recursive: true });
fs.writeFileSync(path.join(DIST, "sdk", sdkPair, "glass_wallet.js"), sdkGlue);
// SDK clients read files inside their configured, CORS-enabled source.
fs.copyFileSync(path.join(DIST, "morps-keys.bin"), path.join(DIST, "sdk", "morps-keys.bin"));
fs.writeFileSync(path.join(DIST, "sdk", "manifest.json"), JSON.stringify({
  glue: `${sdkPair}/glass_wallet.js`,
  wasm: `${sdkPair}/glass_wallet_bg.wasm`,
  network: networkDescription,
}));
fs.cpSync("client/images", path.join(DIST, "images"), { recursive: true });
fs.cpSync("client/fonts", path.join(DIST, "fonts"), { recursive: true });

for (const file of fs.readdirSync(DIST, { recursive: true })) {
  const full = path.join(DIST, file);
  if (!/\.(html|js|css|json|wasm|bin)$/.test(file)) continue;
  const content = fs.readFileSync(full);
  fs.writeFileSync(full + ".br", zlib.brotliCompressSync(content, { params: { [zlib.constants.BROTLI_PARAM_QUALITY]: 11 } }));
  fs.writeFileSync(full + ".gz", zlib.gzipSync(content, { level: 9 }));
}
// sdk/'s wasm is the app's own, compressed once above under its hashed name.
for (const suffix of ["", ".br", ".gz"]) {
  fs.copyFileSync(path.join(DIST, wasm) + suffix, path.join(DIST, "sdk", sdkPair, "glass_wallet_bg.wasm") + suffix);
}

for (const file of fs.readdirSync(ASSETS)) {
  if (!/\.(br|gz)$/.test(file)) {
    const size = (name) => (fs.statSync(path.join(ASSETS, name)).size / 1024).toFixed(0).padStart(6);
    console.log(`${file.padEnd(36)} ${size(file)} KiB, brotli ${size(file + ".br")} KiB`);
  }
}
