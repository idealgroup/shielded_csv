// The web app's server: static files only. The wallet runs in the browser
// and talks to the node's services itself; invites and payment links meet
// through the node's courier (client/src/rendezvous.js), so nothing here
// holds any state, and any static file server that serves dist/ the same way
// would do.
import dotenv from "dotenv";
dotenv.config({ path: ".env.local" });
import http from "node:http";
import https from "node:https";
import fs from "node:fs";
import path from "node:path";

const PORT = process.env.PORT || 3000;
// The built app (npm run build).
const STATIC_ROOT = path.join(process.cwd(), "dist");
const ASSETS_ROOT = path.join(STATIC_ROOT, "assets");
// HTTPS when key.pem/cert.pem exist, plain HTTP otherwise (local development
// on localhost, which browsers treat as a secure context).
const keyPath = path.join(process.cwd(), "key.pem");
const certPath = path.join(process.cwd(), "cert.pem");
const TLS = fs.existsSync(keyPath) && fs.existsSync(certPath);

function json(res, status, data) {
  res.writeHead(status, { "Content-Type": "application/json" });
  res.end(JSON.stringify(data));
}

// Static file serving: hashed files under assets/ are cached for good,
// everything else is revalidated. A file's .br or .gz sibling (written by the
// build) is sent instead when the browser accepts it.
function serveStatic(req, res, filePath) {
  const ext = path.extname(filePath);
  const types = {
    ".html": "text/html",
    ".css": "text/css",
    ".js": "application/javascript",
    ".json": "application/json",
    ".png": "image/png",
    ".ico": "image/x-icon",
    ".wasm": "application/wasm",
    ".woff2": "font/woff2",
    ".txt": "text/plain; charset=utf-8",
  };
  const stat = fs.statSync(filePath);
  const headers = {
    "Content-Type": types[ext] || "application/octet-stream",
    "Cache-Control": filePath.startsWith(ASSETS_ROOT + path.sep) ? "public, max-age=31536000, immutable" : "no-cache",
    Vary: "Accept-Encoding",
  };
  let body = filePath;
  const accepted = req.headers["accept-encoding"] || "";
  for (const [encoding, suffix] of [["br", ".br"], ["gzip", ".gz"]]) {
    if (accepted.includes(encoding) && fs.existsSync(filePath + suffix)) {
      body = filePath + suffix;
      headers["Content-Encoding"] = encoding;
      break;
    }
  }
  // One tag per encoding: each is a representation of its own.
  const etag = `"${stat.size.toString(16)}-${Math.floor(stat.mtimeMs).toString(16)}${headers["Content-Encoding"] ? `-${headers["Content-Encoding"]}` : ""}"`;
  headers.ETag = etag;
  if (req.headers["if-none-match"] === etag) {
    res.writeHead(304, headers);
    return res.end();
  }
  res.writeHead(200, headers);
  fs.createReadStream(body).pipe(res);
}

const handler = async (req, res) => {
  try {
    await route(req, res);
  } catch (err) {
    // A malformed URL is the client's fault; nothing may escape and exit Node.
    const status = err instanceof URIError || err.code === "ERR_INVALID_URL" ? 400 : 500;
    if (status === 500) console.error(err);
    if (!res.headersSent) json(res, status, { error: status === 400 ? "Bad request" : "Internal error" });
    else res.end();
  }
};

async function route(req, res) {
  const requestUrl = new URL(req.url, "http://localhost");
  const root = STATIC_ROOT;
  const requestedPath = requestUrl.pathname === "/" ? "/index.html" : decodeURIComponent(requestUrl.pathname);
  const filePath = path.join(root, requestedPath);
  const relativePath = path.relative(root, filePath);
  if (relativePath.startsWith("..") || path.isAbsolute(relativePath)) {
    return json(res, 403, { error: "Forbidden" });
  }
  if (fs.existsSync(filePath) && fs.statSync(filePath).isFile()) {
    return serveStatic(req, res, filePath);
  }
  // Pages by their name: /explorer is explorer.html.
  if (!path.extname(filePath) && fs.existsSync(filePath + ".html")) {
    return serveStatic(req, res, filePath + ".html");
  }

  json(res, 404, { error: "Not found" });
}

const server = TLS
  ? https.createServer({ key: fs.readFileSync(keyPath), cert: fs.readFileSync(certPath) }, handler)
  : http.createServer(handler);

// HOST narrows the interface (the demo host binds loopback behind Caddy);
// unset, the server listens on all of them.
server.listen(PORT, process.env.HOST, () => {
  console.log(`Listening on ${TLS ? "https" : "http"}://localhost:${PORT}`);
});
