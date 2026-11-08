// Build the wallet mini-app (webxdc) and zip it. Two variants:
//
// - `node build-xdc.mjs` (npm run build:xdc): the bot variant, dist-xdc/ and
//   dist-xdc/glass-wallet.xdc. The chat wallets' UI
//   (client/src/chat-main.jsx), with the wasm wallet seam swapped for
//   xdc/client-wallet-xdc.js, which drives the owner's chat bot over webxdc
//   status updates, and the courier rendezvous for a stub. No wasm inside.
// - `node build-xdc.mjs --bridge` (npm run build:xdc-bridge): the bridge
//   variant, dist-xdc-bridge/ and dist-xdc-bridge/shielded-wallet-bridge.xdc.
//   The real client-wallet.js and the wasm package (client/pkg) inside, the
//   page's fetch bridged to a stateless bridge bot by
//   xdc-bridge/bridge-transport.js, the network from client/network.json
//   (`--network <file>` for another, `--chain local|test|main` over it) with
//   no courier, `BRIDGE` defined true.
//
// - `node build-xdc.mjs --telegram` (npm run build:telegram): the Telegram
//   Mini App (docs/telegram-wallet.md), dist-telegram/, to serve over HTTPS.
//   The bridge variant's app with web/telegram/host.js as its host, the
//   page's own fetch to the node, `TELEGRAM` defined true, and the relay
//   bot's URL and the bot's t.me link in the network (`relay`, `bot`, from
//   the network file or `--relay <url>` / `--bot <link>`). No zip. With
//   `--dev`, a fake of Telegram's script (telegram/dev/) for a plain browser.
//
// Either way: one bundle, no code splitting, no explorer, every URL relative,
// the Tailwind CSS inline, the fonts beside: the webxdc sandbox serves the
// zip's files with no origin of its own and no network.
import * as esbuild from "esbuild";
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import zlib from "node:zlib";
import { shieldPng } from "./xdc/icon.mjs";

const TELEGRAM = process.argv.includes("--telegram");
const BRIDGE = TELEGRAM || process.argv.includes("--bridge");
const DIST = TELEGRAM ? "dist-telegram" : BRIDGE ? "dist-xdc-bridge" : "dist-xdc";
const ASSETS = path.join(DIST, "assets");
const ENTRY = TELEGRAM ? "telegram/main.js" : BRIDGE ? "xdc-bridge/main.js" : "client/src/chat-main.jsx";
const XDC = path.join(DIST, BRIDGE ? "shielded-wallet-bridge.xdc" : "glass-wallet.xdc");
// The network the app is built for: client/network.json as the web build,
// or another file with `--network <file>`; `--chain local|test|main` sets
// the chain over it (the bridge demo runs on the local in-memory chain).
const option = (name) => {
  const at = process.argv.indexOf(name);
  return at >= 0 ? process.argv[at + 1] : undefined;
};
const NETWORK = option("--network") ?? "client/network.json";
const CHAIN = option("--chain");

fs.rmSync(DIST, { recursive: true, force: true });
fs.mkdirSync(ASSETS, { recursive: true });

// The bot variant: the wallet seam and the rendezvous, swapped for the chat versions.
const swap = {
  name: "xdc-swap",
  setup(build) {
    const seams = {
      "./client-wallet.js": path.resolve("xdc/client-wallet-xdc.js"),
      "./rendezvous.js": path.resolve("xdc/rendezvous-stub.js"),
    };
    build.onResolve({ filter: /^\.\/(client-wallet|rendezvous)\.js$/ }, (args) =>
      path.resolve(args.resolveDir) === path.resolve("client/src") ? { path: seams[args.path] } : undefined,
    );
  },
};

const common = {
  bundle: true,
  platform: "browser",
  target: "es2022",
  minify: true,
  logOverride: { "module-level-directive": "silent" },
};

// The QR worker, a script of its own that the app starts by URL.
await esbuild.build({
  ...common,
  entryPoints: ["client/src/qr-worker.js"],
  format: "iife",
  outfile: path.join(ASSETS, "qr-worker.js"),
  // The shield's fill (qr-draw.js) is the chat wallet's here too.
  define: { XDC: "true" },
});

await esbuild.build({
  ...common,
  entryPoints: [ENTRY],
  splitting: false,
  format: "esm",
  jsx: "automatic",
  outfile: path.join(ASSETS, "app.js"),
  plugins: BRIDGE ? [] : [swap],
  // The wasm beside the bundle, imported by its relative path.
  loader: BRIDGE ? { ".wasm": "file" } : {},
  publicPath: "assets",
  assetNames: "[name]-[hash]",
  define: {
    "process.env.NODE_ENV": '"production"',
    QR_WORKER_URL: JSON.stringify("assets/qr-worker.js"),
    XDC: "true",
    BRIDGE: BRIDGE ? "true" : "false",
    TELEGRAM: TELEGRAM ? "true" : "false",
  },
});

// Tailwind, inlined, with the fonts by relative URL.
const cssTmp = path.join(DIST, "app.css");
execFileSync(path.join("node_modules", ".bin", "tailwindcss"), ["-i", "client/src/styles.css", "-o", cssTmp, "--minify"], {
  stdio: "inherit",
});
const css = fs.readFileSync(cssTmp, "utf8").replace(/url\((["']?)\/fonts\//g, "url($1fonts/");
fs.rmSync(cssTmp);

// The network: the wallet modules parse it at import. The bot variant needs
// only its chain (the bot talks to the node); the bridge variant the node
// URLs too, which route its calls through the bridge, and no courier (proofs
// go by relay). The Telegram build keeps the courier: a Mini App has the
// network, so its requests name the courier too and a browser wallet can
// pay them (`--courier <url>` names another).
const networkJson = { ...JSON.parse(fs.readFileSync(NETWORK, "utf8")), ...(CHAIN ? { chain: CHAIN } : {}) };
if (!["local", "test", "main"].includes(networkJson.chain)) throw new Error(`unknown chain ${networkJson.chain}`);
if (TELEGRAM) {
  networkJson.relay = option("--relay") ?? networkJson.relay;
  networkJson.bot = option("--bot") ?? networkJson.bot;
  networkJson.courier = option("--courier") ?? networkJson.courier ?? null;
  if (!networkJson.relay) console.warn("warning: no relay bot URL (--relay): the app cannot reach other wallets");
}
const network = JSON.stringify(BRIDGE ? { ...networkJson, courier: TELEGRAM ? networkJson.courier : null } : { chain: networkJson.chain }).replace(/</g, "\\u003c");
console.log(`network: ${NETWORK}, chain ${networkJson.chain}${BRIDGE ? `, courier ${(TELEGRAM && networkJson.courier) || "none"}` : ""}${TELEGRAM ? `, relay ${networkJson.relay ?? "none"}` : ""}`);

fs.writeFileSync(
  path.join(DIST, "index.html"),
  fs
    .readFileSync(TELEGRAM ? "telegram/index.html" : "xdc/index.html", "utf8")
    .replace("{{css}}", () => css)
    .replace("{{network}}", network)
    // `--dev`: a fake of Telegram's script beside the app, for a plain browser.
    .replace("{{telegram}}", process.argv.includes("--dev") ? "telegram-dev.js" : "https://telegram.org/js/telegram-web-app.js")
    .replace("{{js}}", "assets/app.js"),
);
fs.cpSync("client/fonts", path.join(DIST, "fonts"), { recursive: true });
if (TELEGRAM && process.argv.includes("--dev")) fs.copyFileSync("telegram/dev/telegram-web-app.js", path.join(DIST, "telegram-dev.js"));
if (TELEGRAM) {
  for (const file of fs.readdirSync(DIST, { recursive: true }).map(String).sort()) {
    if (fs.statSync(path.join(DIST, file)).isFile()) console.log(`${file.padEnd(36)} ${(fs.statSync(path.join(DIST, file)).size / 1024).toFixed(0).padStart(6)} KiB`);
  }
  process.exit(0);
}
fs.copyFileSync("xdc/manifest.toml", path.join(DIST, "manifest.toml"));
// The icon is the QR's shield, drawn by xdc/icon.mjs.
fs.writeFileSync(path.join(DIST, "icon.png"), shieldPng(512));

// The .xdc: a zip of the dist with index.html at its root, written here
// (Deflate) so the build needs no zip tool.
function zip(root, entries) {
  const local = [];
  const central = [];
  let offset = 0;
  for (const name of entries) {
    const data = fs.readFileSync(path.join(root, name));
    const deflated = zlib.deflateRawSync(data, { level: 9 });
    const store = deflated.length >= data.length;
    const body = store ? data : deflated;
    const crc = zlib.crc32(data);
    const nameBytes = Buffer.from(name, "utf8");
    const fixed = (signature, extra) => {
      const b = Buffer.alloc(extra ? 46 : 30);
      let p = 0;
      const u16 = (v) => ((b.writeUInt16LE(v, p), (p += 2)));
      const u32 = (v) => ((b.writeUInt32LE(v >>> 0, p), (p += 4)));
      u32(signature);
      if (extra) u16(20); // version made by
      u16(20); // version needed: 2.0, deflate
      u16(0x0800); // flags: UTF-8 names
      u16(store ? 0 : 8);
      u16(0); // time
      u16(0x21); // date: 1980-01-01 (reproducible)
      u32(crc);
      u32(body.length);
      u32(data.length);
      u16(nameBytes.length);
      u16(0); // extra length
      if (extra) {
        u16(0); // comment length
        u16(0); // disk
        u16(0); // internal attributes
        u32(0); // external attributes
        u32(offset);
      }
      return b;
    };
    local.push(fixed(0x04034b50, false), nameBytes, body);
    central.push(fixed(0x02014b50, true), nameBytes);
    offset += 30 + nameBytes.length + body.length;
  }
  const centralBytes = Buffer.concat(central);
  const end = Buffer.alloc(22);
  end.writeUInt32LE(0x06054b50, 0);
  end.writeUInt16LE(0, 4);
  end.writeUInt16LE(0, 6);
  end.writeUInt16LE(entries.length, 8);
  end.writeUInt16LE(entries.length, 10);
  end.writeUInt32LE(centralBytes.length, 12);
  end.writeUInt32LE(offset, 16);
  end.writeUInt16LE(0, 20);
  return Buffer.concat([...local, centralBytes, end]);
}

const files = fs
  .readdirSync(DIST, { recursive: true })
  .map((f) => f.split(path.sep).join("/"))
  .filter((f) => fs.statSync(path.join(DIST, f)).isFile())
  .sort();
fs.writeFileSync(XDC, zip(DIST, files));

for (const file of files) {
  console.log(`${file.padEnd(36)} ${(fs.statSync(path.join(DIST, file)).size / 1024).toFixed(0).padStart(6)} KiB`);
}
console.log(`${path.basename(XDC).padEnd(36)} ${(fs.statSync(XDC).size / 1024).toFixed(0).padStart(6)} KiB`);
