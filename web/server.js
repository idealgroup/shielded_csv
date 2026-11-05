// The web app's server: static files, and the anonymous onboarding metrics
// (client/src/metrics.js). The wallet runs in the browser and talks to the
// node's services itself; invites and payment links meet through the node's
// courier (client/src/rendezvous.js), so the metrics' counts are the only
// state here, and any static file server that serves dist/ the same way would
// do for the app.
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

// Onboarding metrics: how many wallets reached each milestone, per UTC day
// (`{ "2026-11-05": { "wallet_created": 3 } }`), and nothing else: no
// address, header or body is read or kept. Saved whole at most once a second
// after a count, and on SIGTERM or SIGINT, to a temporary file renamed over
// the last.
const MILESTONES = ["wallet_created", "first_coin_received", "first_payment_sent", "backup_restored"];
const METRICS_FILE = process.env.METRICS_FILE || path.join(process.cwd(), "metrics.json");
// A missing or unreadable file, or one not holding an object, starts the
// counts afresh.
let metrics = {};
try {
  const saved = JSON.parse(fs.readFileSync(METRICS_FILE, "utf8"));
  if (typeof saved === "object" && saved !== null && !Array.isArray(saved)) metrics = saved;
} catch {}

// Whether a count is not saved yet, the save waiting for its second, and
// the last save, which the next one waits for.
let dirty = false;
let saveTimer = null;
let saving = Promise.resolve();

function count(milestone) {
  const day = new Date().toISOString().slice(0, 10);
  // A day not holding an object (a hand-edited file, say) starts afresh.
  const counts = metrics[day];
  if (typeof counts !== "object" || counts === null || Array.isArray(counts)) metrics[day] = {};
  metrics[day][milestone] = (metrics[day][milestone] ?? 0) + 1;
  dirty = true;
  saveTimer ??= setTimeout(save, 1000);
}

function save() {
  clearTimeout(saveTimer);
  saveTimer = null;
  saving = saving.then(async () => {
    if (!dirty) return;
    dirty = false;
    try {
      await fs.promises.writeFile(METRICS_FILE + ".tmp", JSON.stringify(metrics));
      await fs.promises.rename(METRICS_FILE + ".tmp", METRICS_FILE);
    } catch (err) {
      // Tried again with the next count, or on exit.
      dirty = true;
      console.error(err);
    }
  });
  return saving;
}

for (const signal of ["SIGTERM", "SIGINT"]) {
  process.on(signal, () => save().then(() => process.exit(0)));
}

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
    // No site may frame the wallet, to trick taps into it; the pages carry
    // their script policy themselves (build.mjs).
    "Content-Security-Policy": "frame-ancestors 'none'",
    "X-Frame-Options": "DENY",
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
  if (req.method === "GET" && requestUrl.pathname === "/metrics") return json(res, 200, metrics);
  if (req.method === "POST" && requestUrl.pathname.startsWith("/metrics/")) {
    const milestone = requestUrl.pathname.slice("/metrics/".length);
    if (!MILESTONES.includes(milestone)) return json(res, 404, { error: "Not found" });
    count(milestone);
    res.writeHead(204);
    return res.end();
  }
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
