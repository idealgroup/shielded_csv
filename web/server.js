// The web app's server: static files, the anonymous onboarding metrics
// (client/src/metrics.js) and the captcha on wallet creation
// (client/src/captcha.js), which, with a faucet, decides which new wallets
// it welcomes. The wallet runs in the browser and talks to the node's
// services itself; payment links meet through the node's
// courier (client/src/rendezvous.js), so the metrics' counts and the day's
// wallet creations are the only state here, and any static file server that
// serves dist/ the same way would do for the app without either.
import dotenv from "dotenv";
dotenv.config({ path: ".env.local" });
import { CappedMap, createChallenge, randomInt, verifySolution } from "altcha-lib";
import { deriveKey } from "altcha-lib/algorithms/pbkdf2";
import crypto from "node:crypto";
import http from "node:http";
import https from "node:https";
import net from "node:net";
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

// Wallet creations: a new wallet starts with coins, minted in the browser
// or, with a faucet, paid by it, so the first FREE_CREATES a client makes in
// a UTC day are free and each one after needs an ALTCHA proof-of-work
// captcha solved. Kept in memory by a keyed hash of the client's address
// (the key is made at start and never stored), never the address itself,
// for at most MAX_CREATORS clients a day; any client beyond those needs the
// captcha.
const FREE_CREATES = 3;
const MAX_CREATORS = 100_000;
const ADDRESS_KEY = crypto.randomBytes(32);
// Signs the challenges. Without CAPTCHA_HMAC_KEY a key is made at start, and
// a challenge handed out before a restart no longer verifies.
const CAPTCHA_KEY = process.env.CAPTCHA_HMAC_KEY || crypto.randomBytes(32).toString("hex");
let creators = { day: "", counts: new Map() };
// The challenges solved, by nonce, so none counts twice. A challenge expires
// after ten minutes; beyond 10 000 the oldest are forgotten.
const solved = new CappedMap({ maxSize: 10_000 });
// The faucet's welcome listener (`glass faucet`, [faucet] welcome_addr), on
// this host: it pays each new wallet let through a welcome.
const WELCOME_URL = process.env.FAUCET_WELCOME_URL;

// The client's address. Behind Caddy, on this host, it is the address Caddy
// puts last in X-Forwarded-For; any other peer could set the header itself.
function clientAddress(req) {
  const peer = req.socket.remoteAddress;
  const forwarded = req.headers["x-forwarded-for"];
  const local = peer === "127.0.0.1" || peer === "::1" || peer === "::ffff:127.0.0.1";
  return local && forwarded ? forwarded.split(",").at(-1).trim() : peer;
}

// What identifies a client: its IPv4 address, or its IPv6 /64, which is the
// smallest block a network hands one subscriber, so one subscriber cannot be
// many clients.
function clientKey(address) {
  const mapped = address.match(/^::ffff:(\d+\.\d+\.\d+\.\d+)$/i);
  if (mapped) return mapped[1];
  if (!net.isIPv6(address)) return address;
  let [head, tail] = address.split("%")[0].split("::");
  const groups = (part) =>
    part
      ? part.split(":").flatMap((g) => {
          if (!g.includes(".")) return [parseInt(g, 16)];
          const [a, b, c, d] = g.split(".").map(Number);
          return [(a << 8) | b, (c << 8) | d];
        })
      : [];
  head = groups(head);
  tail = tail === undefined ? [] : groups(tail);
  const zeros = Array(Math.max(0, 8 - head.length - tail.length)).fill(0);
  return `${[...head, ...zeros, ...tail].slice(0, 4).map((g) => g.toString(16)).join(":")}::/64`;
}

// A JSON body of at most 8 KiB, or null.
async function readJson(req) {
  let body = "";
  for await (const chunk of req) {
    body += chunk;
    if (body.length > 8192) return null;
  }
  try {
    return JSON.parse(body);
  } catch {
    return null;
  }
}

// Whether `payload` (`{ challenge, solution }`) solves a challenge signed
// here that has not expired and was not solved before.
async function solvedOnce(payload) {
  if (!payload?.challenge || !payload.solution) return false;
  const { verified } = await verifySolution({
    challenge: payload.challenge,
    solution: payload.solution,
    deriveKey,
    hmacSignatureSecret: CAPTCHA_KEY,
  }).catch(() => ({ verified: false }));
  return verified && solved.setIfAbsent(payload.challenge.parameters.nonce, true);
}

// Keep listener refusal classes, never arbitrary response text. The app can
// distinguish invalid/configuration errors from capacity that must change.
async function welcome(request) {
  if (!WELCOME_URL) return { welcome: false, error: "disabled" };
  if (typeof request !== "string") return { welcome: false, error: "request" };
  try {
    const res = await fetch(WELCOME_URL, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ request }),
      signal: AbortSignal.timeout(5000),
    });
    if (res.ok) return { welcome: true };
    const answer = await res.json().catch(() => null);
    const error = ["empty", "full", "request"].includes(answer?.error)
      ? answer.error : "unavailable";
    return { welcome: false, error };
  } catch {
    return { welcome: false, error: "unavailable" };
  }
}

// `POST /create` with `{ request }`, the new wallet's request for the
// faucet's welcome where there is a faucet: `{ welcome }` when the wallet
// may be made, `welcome` whether the faucet queued its welcome, else
// `{ challenge }` to solve and send back as `{ challenge, solution, request }`.
// `/welcome-retry` uses the same exchange, always requiring a challenge
// rather than consuming a free creation.
async function create(req, res, retry = false) {
  // A JSON body needs a CORS preflight, which this server never grants, so
  // another site cannot spend a visitor's free creates.
  if (req.headers["content-type"] !== "application/json") return json(res, 415, {});
  if (retry && !WELCOME_URL) return json(res, 503, { welcome: false, error: "disabled" });
  const body = await readJson(req);
  if (retry && typeof body?.request !== "string") return json(res, 400, { welcome: false, error: "request" });
  const day = new Date().toISOString().slice(0, 10);
  if (creators.day !== day) creators = { day, counts: new Map() };
  const client = crypto.createHmac("sha256", ADDRESS_KEY).update(clientKey(clientAddress(req))).digest("base64");
  const made = creators.counts.get(client) ?? 0;
  if (!retry && made < FREE_CREATES && (made > 0 || creators.counts.size < MAX_CREATORS)) {
    creators.counts.set(client, made + 1);
  } else if (!(await solvedOnce(body))) {
    const challenge = await createChallenge({
      algorithm: "PBKDF2/SHA-256",
      cost: 1000,
      counter: randomInt(4000, 2000),
      deriveKey,
      expiresAt: new Date(Date.now() + 600_000),
      hmacSignatureSecret: CAPTCHA_KEY,
    });
    return json(res, 200, { challenge });
  }
  json(res, 200, await welcome(body?.request));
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
    "X-Content-Type-Options": "nosniff",
    // A payment request in a link's query, or a page's address, is not sent on.
    "Referrer-Policy": "no-referrer",
    // The page scans QR codes with the camera and uses nothing else of the device.
    "Permissions-Policy": "camera=(self), microphone=(), geolocation=(), payment=(), usb=()",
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
  if (requestUrl.pathname === "/welcome-retry") {
    if (req.method === "GET") return json(res, 200, { enabled: Boolean(WELCOME_URL) });
    if (req.method === "POST") return create(req, res, true);
  }
  if (req.method === "POST" && requestUrl.pathname === "/create") return create(req, res);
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
