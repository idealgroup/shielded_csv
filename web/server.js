// The web app's server: static files, the anonymous onboarding metrics
// (client/src/metrics.js), the captcha on wallet creation
// (client/src/captcha.js), which, with a faucet, decides which new wallets
// it welcomes, and Report an issue (report-handler.js), which files a
// report as a GitHub issue. The wallet runs in the browser and talks to the
// node's services itself, so the metrics' counts, the day's wallet
// creations and reports, and the reports' contacts file are the only state
// here, and any static file server that serves dist/ the same way would do
// for the app without them.
import dotenv from "dotenv";
dotenv.config({ path: ".env.local" });
import { createChallenge, randomInt, verifySolution } from "altcha-lib";
import { derivePool } from "./derive-pool.js";
import crypto from "node:crypto";
import { isIP } from "node:net";
import http from "node:http";
import https from "node:https";
import { MAX_LEVEL, busy, busyAnswer, challengeLimiter, createAdmissionHandler, json, requestBudget } from "./create-handler.js";
import { watchIntel } from "./ip-intel.js";
import { createContactStore, createReportHandler, gitHubFromEnv } from "./report-handler.js";
import fs from "node:fs";
import path from "node:path";

const PORT = process.env.PORT || 3000;
// The built app (npm run build).
const STATIC_ROOT = path.join(process.cwd(), "dist");
const ASSETS_ROOT = path.join(STATIC_ROOT, "assets");
const SDK_ROOT = path.join(STATIC_ROOT, "sdk");
// HTTPS when key.pem/cert.pem exist, plain HTTP otherwise (local development
// on localhost, which browsers treat as a secure context).
const keyPath = path.join(process.cwd(), "key.pem");
const certPath = path.join(process.cwd(), "cert.pem");
const TLS = fs.existsSync(keyPath) && fs.existsSync(certPath);

// Onboarding metrics: how many wallets reached each milestone, per UTC day
// (`{ "2026-11-05": { "wallet_created": 3 } }`), and nothing else: no
// address, header or body is kept (the request budgets, below, hold only a
// keyed hash of the client's prefix, in memory). Saved whole at most once a second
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
// Nor can either be spent on a report, or a report's on them.
const REPORT_CAPTCHA_KEY = crypto.createHmac("sha256", CAPTCHA_KEY).update("report").digest("hex");
// Each challenge carries its key's signature under a key of its own, so a
// solution is checked by that signature and not by deriving the key again.
const keySecret = (secret) => crypto.createHmac("sha256", secret).update("derived-key").digest("hex");
// The challenges solved, by nonce, so none counts twice, each kept until its
// challenge expires. A full store admits no more solutions rather than
// forget one that could still be replayed.
const solved = new Map();
const MAX_SOLVED = 200_000;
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
function statusAddress(req) {
  const peer = req.socket.remoteAddress;
  // Only the explicitly trusted local reverse proxy can supply a client IP.
  // Caddy appends the actual peer as the last forwarded address.
  if (process.env.TRUST_PROXY === "loopback" && ["127.0.0.1", "::1", "::ffff:127.0.0.1"].includes(peer)) {
    const forwarded = req.headers["x-forwarded-for"]?.split(",").at(-1)?.trim();
    if (isIP(forwarded ?? "")) return forwarded;
  }
  return peer;
}
const statusClient = (req) => statusClientKey(statusAddress(req));
// Lookup challenges cost a derivation too, so each client may be made only
// so many (create-handler.js).
const statusChallengeWait = challengeLimiter();
async function statusChallenge(req, res, data) {
  if (overloaded()) return busy(res, 2);
  const wait = statusChallengeWait(statusAddress(req), Date.now());
  if (wait) return busy(res, wait);
  return json(res, 200, { challenge: await captchaChallenge(STATUS_CAPTCHA_KEY, data) });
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
    hmacKeySignatureSecret: keySecret(secret),
  }).catch(() => ({ verified: false }));
  return verified;
}

async function solvedOnce(payload) {
  if (!(await verifiedSolution(payload, CAPTCHA_KEY))) return false;
  const { nonce, expiresAt } = payload.challenge.parameters;
  const now = Date.now() / 1000;
  for (const [old, expires] of solved) if (expires < now) solved.delete(old);
  if (solved.has(nonce) || solved.size >= MAX_SOLVED) return false;
  solved.set(nonce, expiresAt);
  return true;
}

// The solver's work at level L (from 1) is a counter drawn from
// [base, 2·base]·2^(L−1), walked from 0, each step one Argon2id derivation
// of CAPTCHA_MEMORY KiB (16 MiB: about 27 ms on a desktop core, in the
// browser as here): about 0.6 s at level 1, doubling per level. Checking a
// solution costs no derivation (the key's signature), and making a
// challenge one, on two threads of their own (derive-pool.js), so a flood
// of requests for challenges never holds up the rest of the server, and
// each client may ask for only so many (create-handler.js,
// `challengeLimiter`). The challenge lives ten minutes, or sixteen times a
// desktop's expected solve once that is longer, for slow phones.
// CAPTCHA_COUNTER and CAPTCHA_MEMORY make it small for tests.
const BASE_COUNTER = Number(process.env.CAPTCHA_COUNTER) || 15;
const MEMORY = Number(process.env.CAPTCHA_MEMORY) || 16_384;
const DERIVATION_MS = 27 * MEMORY / 16_384;
const deriveKey = derivePool(2);
// About two seconds of the pool's work (two threads, 27 ms a key): with more
// waiting, a new request is told to come back (`busy`) instead of waiting
// past its client's timeout.
const overloaded = () => deriveKey.pending() >= 150;
const captchaChallenge = (secret = CAPTCHA_KEY, data, level = 1) => {
  const scale = 2 ** (Math.min(Math.max(level, 1), MAX_LEVEL) - 1);
  const expected = 1.5 * BASE_COUNTER * scale * DERIVATION_MS;
  return createChallenge({
    algorithm: "ARGON2ID",
    cost: 1,
    memoryCost: MEMORY,
    counter: randomInt(2 * BASE_COUNTER * scale, BASE_COUNTER * scale),
    deriveKey,
    expiresAt: new Date(Date.now() + Math.max(600_000, 16 * expected)),
    hmacSignatureSecret: secret,
    hmacKeySignatureSecret: keySecret(secret),
    data,
  });
};

// Keep listener refusal classes, never arbitrary response text. The app can
// distinguish invalid/configuration errors from capacity that must change.
// `level` is the proof-of-work level this admission was asked: the faucet
// pays the welcomes asked the lowest first.
async function welcome(request, level) {
  if (!WELCOME_URL) return { welcome: false, error: "disabled" };
  if (typeof request !== "string") return { welcome: false, error: "request" };
  try {
    const res = await fetch(WELCOME_URL, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ request, level }),
      signal: AbortSignal.timeout(5000),
    });
    const answer = await res.json().catch(() => null);
    if (res.ok) {
      const receipt = { welcome: true, ...(["new", "pending", "redelivering"].includes(answer?.payment_status) ? { payment_status: answer.payment_status } : {}) };
      // `queued`, the faucet's backlog, stays with the admission handler.
      return { ...receipt, ...paymentTargets(answer), ...(Number.isInteger(answer?.queued) ? { queued: answer.queued } : {}) };
    }
    const error = ["empty", "full", "request"].includes(answer?.error)
      ? answer.error : "unavailable";
    // A full recovery queue says nothing of the welcome queue: the admission
    // handler keeps `recovery`, and does not read it as a backlog.
    return { welcome: false, error, ...(error === "full" && answer?.recovery === true ? { recovery: true } : {}) };
  } catch {
    return { welcome: false, error: "unavailable" };
  }
}

// Whether the faucet knows `request`'s welcome (create-handler.js asks, for
// a retry from a client at its welcome caps): its read-only
// `/welcome-status` names a coin paid to the request's mailbox, leaves the
// list out as too long to give, or says the welcome is `queued`, waiting
// for a batch. An empty list and not queued is no welcome (an older faucet
// gives no `queued`, so one queued and unpaid then reads as none); a
// request the faucet cannot pay is none. Throws when the faucet cannot be
// asked.
async function welcomeKnown(request) {
  const res = await fetch(welcomeStatusUrl(), {
    method: "POST", headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ request }), signal: AbortSignal.timeout(5000),
  });
  const value = await res.json().catch(() => null);
  if (res.status === 400 && value?.error === "request") return false;
  if (!res.ok || typeof value !== "object" || value === null || Array.isArray(value)) throw new Error("unavailable");
  const coins = value.payment_coins;
  return value.queued === true || coins === undefined || (Array.isArray(coins) && coins.length > 0);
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
    return statusChallenge(req, res, data);
  }
  // Verification yields. Reserve the nonce before any lookup, checking
  // capacity again so concurrent solutions cannot overfill this bound.
  if (!statusHasCapacity(client, res)) return;
  const nonce = body.challenge.parameters.nonce;
  if (statusSolved.has(nonce)) return statusChallenge(req, res, data);
  statusSolved.set(nonce, { expires: Date.now() + 600_000, client });
  statusClients.set(client, (statusClients.get(client) ?? 0) + 1);
  try {
    const answer = await fetch(welcomeStatusUrl(), {
      method: "POST", headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ request: body.request }), signal: AbortSignal.timeout(5000),
    });
    const value = await answer.json().catch(() => null);
    // `queued` passes only as a boolean, and only when the faucet gives it.
    if (answer.ok) return json(res, 200, { ...paymentTargets(value), ...(typeof value?.queued === "boolean" ? { queued: value.queued } : {}) });
    if (answer.status === 400 && value?.error === "request") return json(res, 400, { error: "request" });
  } catch {}
  return json(res, 503, { error: "unavailable" });
}

// `POST /create` with `{ request }`, the new wallet's request for the
// faucet's welcome where there is a faucet: `{ welcome }` when the wallet
// may be made, `welcome` whether the faucet queued its welcome, else
// `{ challenge }` to solve and send back as `{ challenge, solution, request }`.
// `/welcome-retry` uses the same exchange, always requiring a challenge
// rather than consuming a free creation. A client at its welcome caps is
// answered `{ welcome: false, error: "limit" }` instead.
const create = createAdmissionHandler({
  welcomeEnabled: Boolean(WELCOME_URL),
  solvedOnce,
  welcome,
  welcomeKnown,
  createChallenge: (level) => captchaChallenge(CAPTCHA_KEY, { level }, level),
  trustProxy: process.env.TRUST_PROXY === "loopback",
  overloaded,
  // Hosting, VPN and Tor addresses (ip-intel-update.mjs writes the file).
  ...(process.env.IP_INTEL_FILE ? { intel: watchIntel(process.env.IP_INTEL_FILE) } : {}),
});

// Report an issue (report-handler.js): on when a GitHub App is configured
// (REPORT_GITHUB_APP_ID, REPORT_GITHUB_INSTALLATION_ID and
// REPORT_GITHUB_PRIVATE_KEY_B64, filing in REPORT_GITHUB_REPO), and a
// reporter's contact kept only where REPORT_CONTACTS_FILE names a file. Its
// challenges are a fixed level 2 (about 1.2 s on a desktop core) under a key
// of their own, and limited per client as /create's are.
const github = gitHubFromEnv(process.env);
// The caps: a whole number of at least `least` (1 for a client's, so a cap
// cannot be removed by setting it to 0; 0 for the server's, which then takes
// no reports), else the default, said once in the log.
const limit = (name, fallback, least) => {
  const raw = process.env[name];
  if (raw === undefined || raw === "") return fallback;
  const value = Number(raw);
  if (Number.isInteger(value) && value >= least) return value;
  console.error(`report: ${name} must be a whole number of at least ${least}; using ${fallback}`);
  return fallback;
};
// A contacts file that cannot be read or written turns contacts off rather
// than stopping the server.
let saveContact = null;
if (process.env.REPORT_CONTACTS_FILE) {
  try {
    saveContact = createContactStore(process.env.REPORT_CONTACTS_FILE);
  } catch (err) {
    console.error(`report: REPORT_CONTACTS_FILE is unusable (${err.code ?? "error"}); contacts are off`);
  }
}
// The network this server serves, from its own network.json (`main` or
// `staging`): the issue's `network:` label and Context row are this, never
// what a client says. Anything else, or no readable file, names none.
let servedNetwork = null;
try {
  const served = JSON.parse(fs.readFileSync(path.join(STATIC_ROOT, "network.json"), "utf8"))?.network;
  if (served === "main" || served === "staging") servedNetwork = served;
} catch {}
const report = createReportHandler({
  enabled: Boolean(github),
  network: servedNetwork,
  contacts: Boolean(saveContact),
  verify: (payload) => verifiedSolution(payload, REPORT_CAPTCHA_KEY),
  createChallenge: () => captchaChallenge(REPORT_CAPTCHA_KEY, { purpose: "report" }, 2),
  challengeWait: challengeLimiter(),
  overloaded,
  fileIssue: github?.fileIssue,
  findIssue: github?.findIssue,
  ...(saveContact ? { saveContact } : {}),
  clientAddress: statusAddress,
  clientKey: statusClientKey,
  hourly: limit("REPORT_HOURLY", 5, 1),
  daily: limit("REPORT_DAILY", 20, 1),
  dailyTotal: limit("REPORT_DAILY_TOTAL", 100, 0),
});

// Static file serving: hashed files under assets/, and the wallet module's
// under a directory of sdk/ named by their content, are cached for good;
// everything else, sdk/manifest.json included, is revalidated. A file's .br or .gz sibling (written by the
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
    "Cache-Control": filePath.startsWith(ASSETS_ROOT + path.sep) || (filePath.startsWith(SDK_ROOT + path.sep) && path.dirname(filePath) !== SDK_ROOT)
      ? "public, max-age=31536000, immutable"
      : "no-cache",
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
  // The wallet module and its manifest, which other sites' pages and servers
  // load (build.mjs): public files, for any origin to read.
  if (filePath.startsWith(SDK_ROOT + path.sep)) headers["Access-Control-Allow-Origin"] = "*";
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

// Every request's client takes a token from its budgets (create-handler.js)
// before any body is read, file looked up or handler run; a spent budget is
// answered `busy` (a page load with a page that loads itself again), and a
// refused milestone post is not counted.
// `REQUEST_LIMITS=off` turns the budgets off.
const budgetWait = requestBudget({
  enabled: process.env.REQUEST_LIMITS !== "off",
  trustProxy: process.env.TRUST_PROXY === "loopback",
});

async function route(req, res) {
  const requestUrl = new URL(req.url, "http://localhost");
  const wait = budgetWait(req, requestUrl.pathname);
  if (wait) {
    // As on the files themselves (serveStatic) and their 404: without the
    // header a page of another origin sees a failed request, not a 429.
    if (requestUrl.pathname.startsWith("/sdk/")) res.setHeader("Access-Control-Allow-Origin", "*");
    return busyAnswer(req, res, wait);
  }
  // This hour's and the last hour's admission counts (create-handler.js,
  // `stats`), for the operator's monitor: aggregate, never an address.
  if (req.method === "GET" && requestUrl.pathname === "/metrics/admission") {
    res.setHeader("Cache-Control", "no-store");
    return json(res, 200, create.stats());
  }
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
  if (requestUrl.pathname === "/report") {
    if (req.method === "GET") return report.status(req, res);
    if (req.method === "POST") return report.submit(req, res);
  }
  if (req.method === "POST" && requestUrl.pathname === "/report/challenge") return report.challenge(req, res);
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

  // A module build that is gone reads as gone from another origin too:
  // without the header a page there sees a failed request, not a 404, and
  // cannot tell that the manifest it holds names an earlier build.
  if (filePath.startsWith(SDK_ROOT + path.sep)) res.setHeader("Access-Control-Allow-Origin", "*");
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
