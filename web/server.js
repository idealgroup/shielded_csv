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
import { isIP } from "node:net";
import http from "node:http";
import https from "node:https";
import { createAdmissionHandler, json } from "./create-handler.js";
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

// Signs the challenges. Without CAPTCHA_HMAC_KEY a key is made at start, and
// a challenge handed out before a restart no longer verifies.
const CAPTCHA_KEY = process.env.CAPTCHA_HMAC_KEY || crypto.randomBytes(32).toString("hex");
// Status proofs cannot authorize creation/recovery, or vice versa.
const STATUS_CAPTCHA_KEY = crypto.createHmac("sha256", CAPTCHA_KEY).update("welcome-status").digest("hex");
// The challenges solved, by nonce, so none counts twice. A challenge expires
// after ten minutes; beyond 10 000 the oldest are forgotten.
const solved = new CappedMap({ maxSize: 10_000 });
// Keep status nonces until every challenge this process could have issued
// for them has expired. A full cache refuses reads rather than permitting
// an unexpired proof to be replayed after eviction.
const statusSolved = new Map();
const statusClients = new Map();
// One IPv6 subscriber usually holds a whole /64, so its addresses share a
// quota: rotating within the prefix cannot multiply it. IPv4, and IPv4
// mapped into IPv6, count by address.
function statusClientKey(address) {
  if (isIP(address ?? "") !== 6) return address;
  const bare = address.split("%")[0].toLowerCase();
  const mapped = /^::ffff:(\d+\.\d+\.\d+\.\d+)$/.exec(bare);
  if (mapped) return mapped[1];
  const [head, tail = null] = bare.split("::");
  const left = head ? head.split(":") : [];
  const right = tail ? tail.split(":") : [];
  // A dotted IPv4 tail stands for two groups.
  const zeros = tail === null ? 0 : 8 - left.length - right.length - (right.at(-1)?.includes(".") ? 1 : 0);
  const prefix = [...left, ...Array(zeros).fill("0"), ...right].slice(0, 4);
  return `${prefix.map(group => parseInt(group, 16).toString(16)).join(":")}::/64`;
}
function statusClient(req) {
  const peer = req.socket.remoteAddress;
  // Only the explicitly trusted local reverse proxy can supply a client IP.
  // Caddy appends the actual peer as the last forwarded address.
  if (process.env.TRUST_PROXY === "loopback" && ["127.0.0.1", "::1", "::ffff:127.0.0.1"].includes(peer)) {
    const forwarded = req.headers["x-forwarded-for"]?.split(",").at(-1)?.trim();
    if (isIP(forwarded ?? "")) return statusClientKey(forwarded);
  }
  return statusClientKey(peer);
}
function statusHasCapacity(client, res) {
  const now = Date.now();
  for (const [nonce, { expires, client }] of statusSolved) {
    if (expires > now) break;
    statusSolved.delete(nonce);
    const remaining = statusClients.get(client) - 1;
    if (remaining) statusClients.set(client, remaining);
    else statusClients.delete(client);
  }
  if ((statusClients.get(client) ?? 0) >= 100) {
    res.setHeader("Retry-After", "600");
    json(res, 429, { error: "rate_limited" });
    return false;
  }
  if (statusSolved.size >= 10_000) {
    json(res, 503, { error: "unavailable" });
    return false;
  }
  return true;
}
// The faucet's welcome listener (`glass faucet`, [faucet] welcome_addr), on
// this host: it pays each new wallet let through a welcome.
const WELCOME_URL = process.env.FAUCET_WELCOME_URL;

// The read-only sibling is a separate route: an older faucet returning 404
// cannot accidentally interpret inspection as another welcome submission.
const welcomeStatusUrl = () => {
  const url = new URL(WELCOME_URL);
  url.pathname = url.pathname.replace(/\/+$/, "").replace(/[^/]*$/, "welcome-status");
  return url;
};

// A complete optional target set, shared by admission and read-only lookup.
// Unknown and malformed metadata remain absent rather than invented empty.
function paymentTargets(answer) {
  const coins = answer?.payment_coins;
  return Array.isArray(coins) && coins.length <= 10_000
    && coins.every(coin => typeof coin === "string" && /^[0-9a-f]{64}$/i.test(coin))
    ? { payment_coins: [...new Set(coins.map(coin => coin.toLowerCase()))] } : {};
}

// Whether `payload` (`{ challenge, solution }`) solves an unexpired challenge
// signed for this purpose. Each caller consumes its nonce before proceeding.
async function verifiedSolution(payload, secret) {
  if (!payload?.challenge || !payload.solution) return false;
  const { verified } = await verifySolution({
    challenge: payload.challenge,
    solution: payload.solution,
    deriveKey,
    hmacSignatureSecret: secret,
  }).catch(() => ({ verified: false }));
  return verified;
}

async function solvedOnce(payload) {
  return await verifiedSolution(payload, CAPTCHA_KEY) && solved.setIfAbsent(payload.challenge.parameters.nonce, true);
}

const captchaChallenge = (secret = CAPTCHA_KEY, data) => createChallenge({
  algorithm: "PBKDF2/SHA-256",
  cost: 1000,
  counter: randomInt(4000, 2000),
  deriveKey,
  expiresAt: new Date(Date.now() + 600_000),
  hmacSignatureSecret: secret,
  data,
});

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
    const answer = await res.json().catch(() => null);
    if (res.ok) {
      const receipt = { welcome: true, ...(["new", "pending", "redelivering"].includes(answer?.payment_status) ? { payment_status: answer.payment_status } : {}) };
      return { ...receipt, ...paymentTargets(answer) };
    }
    const error = ["empty", "full", "request"].includes(answer?.error)
      ? answer.error : "unavailable";
    return { welcome: false, error };
  } catch {
    return { welcome: false, error: "unavailable" };
  }
}

// Each inspection needs fresh proof of work, bound to this request. This
// does not authenticate wallet ownership or touch free creates, admission,
// or proof delivery. JSON POST avoids requests in URLs; no CORS preflight
// is granted by this server.
async function welcomeStatus(req, res) {
  res.setHeader("Cache-Control", "no-store");
  if (req.headers["content-type"] !== "application/json") return json(res, 415, {});
  if (!WELCOME_URL) return json(res, 503, { error: "disabled" });
  let raw = "", bytes = 0, body;
  for await (const chunk of req) {
    bytes += chunk.length;
    if (bytes > 8192) return json(res, 400, { error: "request" });
    raw += chunk;
  }
  try { body = JSON.parse(raw); } catch {}
  if (typeof body?.request !== "string") return json(res, 400, { error: "request" });
  const client = statusClient(req);
  if (!statusHasCapacity(client, res)) return;
  const data = { request: crypto.createHash("sha256").update(body.request).digest("hex") };
  if (body.challenge?.parameters?.data?.request !== data.request || !(await verifiedSolution(body, STATUS_CAPTCHA_KEY))) {
    return json(res, 200, { challenge: await captchaChallenge(STATUS_CAPTCHA_KEY, data) });
  }
  // Verification yields. Reserve the nonce before any lookup, checking
  // capacity again so concurrent solutions cannot overfill this bound.
  if (!statusHasCapacity(client, res)) return;
  const nonce = body.challenge.parameters.nonce;
  if (statusSolved.has(nonce)) return json(res, 200, { challenge: await captchaChallenge(STATUS_CAPTCHA_KEY, data) });
  statusSolved.set(nonce, { expires: Date.now() + 600_000, client });
  statusClients.set(client, (statusClients.get(client) ?? 0) + 1);
  try {
    const answer = await fetch(welcomeStatusUrl(), {
      method: "POST", headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ request: body.request }), signal: AbortSignal.timeout(5000),
    });
    const value = await answer.json().catch(() => null);
    if (answer.ok) return json(res, 200, paymentTargets(value));
    if (answer.status === 400 && value?.error === "request") return json(res, 400, { error: "request" });
  } catch {}
  return json(res, 503, { error: "unavailable" });
}

// `POST /create` with `{ request }`, the new wallet's request for the
// faucet's welcome where there is a faucet: `{ welcome }` when the wallet
// may be made, `welcome` whether the faucet queued its welcome, else
// `{ challenge }` to solve and send back as `{ challenge, solution, request }`.
// `/welcome-retry` uses the same exchange, always requiring a challenge
// rather than consuming a free creation.
const create = createAdmissionHandler({
  welcomeEnabled: Boolean(WELCOME_URL),
  solvedOnce,
  welcome,
  createChallenge: () => captchaChallenge(),
});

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
  if (req.method === "POST" && requestUrl.pathname === "/welcome-status") return welcomeStatus(req, res);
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
  console.log(`Listening on ${TLS ? "https" : "http"}://localhost:${server.address().port}`);
});
