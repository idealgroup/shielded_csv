// Serve a mini-app build as a webxdc host would, with a dev webxdc.js in
// place of the host's: `npm run build:xdc && npm run dev:xdc` (the bot
// variant, dist-xdc/, a fake bot in the page), or `npm run build:xdc-bridge
// && npm run dev:xdc-bridge` (the bridge variant, dist-xdc-bridge/, a fake
// bridge in the page whose `http` calls this server makes against the real
// node, as the bridge bot would). Then open http://localhost:3100/.
import fs from "node:fs";
import http from "node:http";
import path from "node:path";

const BRIDGE = process.argv.includes("--bridge");
const DIST = path.resolve(BRIDGE ? "dist-xdc-bridge" : "dist-xdc");
const DEV = path.resolve(BRIDGE ? "xdc-bridge/dev" : "xdc/dev");
const XDC = path.resolve("xdc");
const PORT = Number(process.env.PORT) || 3100;
const TYPES = {
  ".html": "text/html; charset=utf-8",
  ".js": "text/javascript; charset=utf-8",
  ".mjs": "text/javascript; charset=utf-8",
  ".css": "text/css; charset=utf-8",
  ".png": "image/png",
  ".wasm": "application/wasm",
  ".woff2": "font/woff2",
  ".toml": "text/plain; charset=utf-8",
};

// The bridge bot's `http` call, made here: `{ method, url, headers?, body? |
// body_b64? }` in, `{ status, content_type, body | body_b64 }` out.
async function proxy(req, res) {
  let raw = "";
  for await (const chunk of req) raw += chunk;
  try {
    const a = JSON.parse(raw);
    const init = { method: a.method || "GET", headers: {} };
    if (a.headers?.["content-type"]) init.headers["content-type"] = a.headers["content-type"];
    if (typeof a.body === "string") init.body = a.body;
    else if (typeof a.body_b64 === "string") init.body = Buffer.from(a.body_b64, "base64");
    const upstream = await fetch(a.url, init);
    const type = upstream.headers.get("content-type") || "";
    const bytes = Buffer.from(await upstream.arrayBuffer());
    const out = { status: upstream.status, content_type: type };
    if (type.startsWith("application/octet-stream") || !isUtf8(bytes)) out.body_b64 = bytes.toString("base64");
    else out.body = bytes.toString("utf8");
    res.writeHead(200, { "Content-Type": "application/json" });
    res.end(JSON.stringify({ ok: out }));
  } catch (e) {
    res.writeHead(200, { "Content-Type": "application/json" });
    res.end(JSON.stringify({ err: String(e.message ?? e) }));
  }
}

function isUtf8(bytes) {
  try {
    new TextDecoder("utf-8", { fatal: true }).decode(bytes);
    return true;
  } catch {
    return false;
  }
}

http
  .createServer((req, res) => {
    let file = decodeURIComponent(new URL(req.url, "http://x").pathname);
    if (BRIDGE && file === "/bridge-http" && req.method === "POST") return void proxy(req, res);
    if (file === "/") file = "/index.html";
    const full =
      file === "/webxdc.js"
        ? path.join(DEV, "webxdc.js")
        : file === "/bech32m.mjs"
          ? path.join(XDC, "bech32m.mjs")
          : file.startsWith("/dev/")
            ? path.join(DEV, file.slice(5))
            : path.join(DIST, file);
    if (!full.startsWith(DIST) && !full.startsWith(DEV) && !full.startsWith(XDC)) return void res.writeHead(403).end();
    fs.readFile(full, (err, data) => {
      if (err) return void res.writeHead(404).end("not found");
      res.writeHead(200, { "Content-Type": TYPES[path.extname(full)] ?? "application/octet-stream", "Cache-Control": "no-store" });
      res.end(data);
    });
  })
  .listen(PORT, () => console.log(`mini-app dev shim (${BRIDGE ? "bridge" : "bot"} variant) on http://localhost:${PORT}/`));
