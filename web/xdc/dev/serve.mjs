// Serve dist-xdc/ as a webxdc host would, with xdc/dev/webxdc.js in place of
// the host's and the fake bot behind it: `npm run build:xdc && npm run
// dev:xdc`, then open http://localhost:3100/.
import fs from "node:fs";
import http from "node:http";
import path from "node:path";

const DIST = path.resolve("dist-xdc");
const DEV = path.resolve("xdc/dev");
const PORT = Number(process.env.PORT) || 3100;
const TYPES = {
  ".html": "text/html; charset=utf-8",
  ".js": "text/javascript; charset=utf-8",
  ".mjs": "text/javascript; charset=utf-8",
  ".css": "text/css; charset=utf-8",
  ".png": "image/png",
  ".woff2": "font/woff2",
  ".toml": "text/plain; charset=utf-8",
};

http
  .createServer((req, res) => {
    let file = decodeURIComponent(new URL(req.url, "http://x").pathname);
    if (file === "/") file = "/index.html";
    const XDC = path.resolve("xdc");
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
  .listen(PORT, () => console.log(`mini-app dev shim on http://localhost:${PORT}/`));
