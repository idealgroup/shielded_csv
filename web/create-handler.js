// Shared /create and /welcome-retry admission handler. Each instance owns its
// client counters and cached initial results. Crypto verification, challenge
// generation and listener submission are injected asynchronous boundaries.
// Also the per-client token buckets (`bucketLimiter`) behind its challenge
// limits and the whole server's request budgets (`requestBudget`).
import crypto from "node:crypto";
import net from "node:net";

// Wallet creations: a new wallet starts with coins, minted in the browser
// or, with a faucet, paid by it. Each admission costs a client more ALTCHA
// proof of work than the last: the work doubles with each level up to
// MAX_LEVEL, and nothing is ever refused, so a shared address still gets
// through, only slower. A client counts in two tiers, its own address (an
// IPv4 address or IPv6 /64) and its network (an IPv4 /24 or IPv6 /48, so a
// block of addresses is not many clients), and the higher tier's level
// applies. A count falls by one each hour. Counts are kept in memory by a
// keyed hash of the prefix (the key is made at start and never stored),
// never the address itself.
const TIERS = [
  { v4: 32, v6: 64, free: 1, step: 1 },
  { v4: 24, v6: 48, free: 8, step: 4 },
];
// An address of a hosting provider, a VPN or a Tor exit (ip-intel.js) is
// never let in free: it costs at least FLAGGED_LEVEL (about 20 s on a
// desktop core), and it also counts under its network operator (AS number),
// a level more per two admissions, so servers rented by the hundred from one
// provider share one count.
export const FLAGGED_LEVEL = 6;
const OPERATOR = { free: 0, step: 2 };
const HOUR = 3_600_000;
// The most work a client is ever asked for: about 5 minutes on a desktop
// core (server.js), so a busy shared address or VPN waits, never days.
export const MAX_LEVEL = 10;
// While the faucet holds more than a batch of welcomes, every admission, a
// first one included, costs at least SURGE_LEVEL (about 10 s on a desktop
// core), so flooding the queue from many addresses costs work too. The
// backlog is what the faucet last reported, trusted for SURGE_FOR.
const SURGE_BACKLOG = 100;
export const SURGE_LEVEL = 5;
const SURGE_FOR = 60_000;
// So does sustained demand: SURGE_RATE new welcomes paid within an hour. A
// rush of new users stays under it for a while; a farm spread over many
// addresses that keeps the backlog short does not.
export const SURGE_RATE = 1000;
// Counts kept at most; past it, untracked clients share one count per tier.
const MAX_CLIENTS = 200_000;
const MAX_REQUESTS = 100_000;

// The client's address. Behind Caddy, on this host (`TRUST_PROXY=loopback`),
// it is the address Caddy puts last in X-Forwarded-For; any other peer could
// set the header itself.
function clientAddress(req, trustProxy) {
  const peer = req.socket.remoteAddress;
  if (trustProxy && ["127.0.0.1", "::1", "::ffff:127.0.0.1"].includes(peer)) {
    const forwarded = req.headers["x-forwarded-for"]?.split(",").at(-1)?.trim();
    if (net.isIP(forwarded ?? "")) return forwarded;
  }
  return peer;
}

// The 16-bit groups of an IPv6 address, or null for any other.
function groups6(address) {
  if (!net.isIPv6(address)) return null;
  const [head, tail] = address.split("%")[0].split("::");
  const groups = (part) =>
    part
      ? part.split(":").flatMap((g) => {
          if (!g.includes(".")) return [parseInt(g, 16)];
          const [a, b, c, d] = g.split(".").map(Number);
          return [(a << 8) | b, (c << 8) | d];
        })
      : [];
  const left = groups(head);
  const right = tail === undefined ? [] : groups(tail);
  return [...left, ...Array(Math.max(0, 8 - left.length - right.length)).fill(0), ...right];
}

// The prefix of `address` a tier counts by: IPv4 (and IPv4 mapped into IPv6)
// by its first `v4` bits, IPv6 by its first `v6`.
export function clientPrefix(address, { v4, v6 }) {
  const mapped = address.match(/^::ffff:(\d+\.\d+\.\d+\.\d+)$/i);
  const ipv4 = mapped ? mapped[1] : net.isIPv4(address) ? address : null;
  if (ipv4) {
    const octets = ipv4.split(".").map(Number).slice(0, v4 / 8);
    return `${[...octets, ...Array(4 - octets.length).fill(0)].join(".")}/${v4}`;
  }
  const groups = groups6(address);
  if (!groups) return address;
  return `${groups.slice(0, v6 / 16).map((g) => g.toString(16)).join(":")}::/${v6}`;
}

// The level a tier asks of a client that has `count` admissions.
const tierLevel = (count, { free, step }) => (count < free ? 0 : 1 + Math.floor((count - free) / step));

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

export function json(res, status, data) {
  res.writeHead(status, { "Content-Type": "application/json" });
  res.end(JSON.stringify(data));
}

// Token buckets per client, counted in tiers like the admission counts: each
// tier (`{ v4, v6, burst, perMinute }`) keys a client by its prefix of `v4`
// or `v6` bits, holds up to `burst` tokens and refills `perMinute` a minute,
// and a request must find a token in every tier. Buckets are kept in memory
// by an HMAC of the prefix under a key made here and never stored, never the
// address itself, at most `maxClients` a tier. When a tier is full, buckets
// refilled to their burst (the same as none) are dropped, at most once a
// minute; if it is still full, `overflow` decides for a client it does not
// hold: "share" counts every such client in one bucket of the tier, so a
// full table limits more rather than less; "open" leaves the client
// unlimited at that tier.
//
// `check(address, time)` → `{ wait, take }`: `wait` 0 when a request fits
// every tier, else the whole seconds (at least 1) until it would; `take()`
// takes its token from each tier. `take` must run in the same synchronous
// turn as its `check`, so that several limiters can be checked first and all
// taken from only when every one fits (`takeAll`).
export function bucketLimiter({ tiers, maxClients = MAX_CLIENTS, overflow = "share" }) {
  const key = crypto.randomBytes(32);
  const buckets = tiers.map(() => new Map());
  const pruned = tiers.map(() => 0);
  function check(address, time) {
    const states = tiers.map((limit, i) => {
      let name = crypto.createHmac("sha256", key).update(clientPrefix(address, limit)).digest("base64");
      const map = buckets[i];
      if (!map.has(name) && map.size >= maxClients) {
        if (time - pruned[i] > 60_000) {
          pruned[i] = time;
          // A bucket refilled to its burst is the same as none.
          for (const [k, { tokens, at }] of map) {
            if (tokens + ((time - at) * limit.perMinute) / 60_000 >= limit.burst) map.delete(k);
          }
        }
        if (map.size >= maxClients) {
          if (overflow === "open") return null;
          name = "overflow";
        }
      }
      const entry = map.get(name) ?? { tokens: limit.burst, at: time };
      const tokens = Math.min(limit.burst, entry.tokens + ((time - entry.at) * limit.perMinute) / 60_000);
      return { map, name, tokens, limit };
    }).filter(Boolean);
    const wait = Math.max(0, ...states.map(({ tokens, limit }) => (tokens >= 1 ? 0 : ((1 - tokens) * 60_000) / limit.perMinute)));
    return {
      wait: wait ? Math.ceil(wait / 1000) : 0,
      take: () => {
        for (const { map, name, tokens } of states) map.set(name, { tokens: tokens - 1, at: time });
      },
    };
  }
  return { check };
}

// `(limiters, address, time)` → 0 and a token taken from every one of
// `limiters` (from `bucketLimiter`), or, when any is spent, the most seconds
// any asks to wait, with nothing taken from any: a refused request costs its
// client nothing, so one held back recovers at the refill rate.
export function takeAll(limiters, address, time) {
  const checks = limiters.map((limiter) => limiter.check(address, time));
  const wait = Math.max(0, ...checks.map(({ wait }) => wait));
  if (wait) return wait;
  for (const { take } of checks) take();
  return 0;
}

// Making a challenge costs the server an Argon2id derivation, so each
// address (an IPv4 address or IPv6 /64) may be made CHALLENGES[0].burst at
// once and then one every few seconds, and each network (/24 or /48) more:
// a client that asks faster is told to wait (`busy`), and one flooding from
// a few addresses delays only itself. Kept like the admission counts, by
// keyed hash, at most MAX_CLIENTS a tier; past that new clients share one
// bucket.
const CHALLENGES = [
  { v4: 32, v6: 64, burst: 20, perMinute: 20 },
  { v4: 24, v6: 48, burst: 60, perMinute: 60 },
];

// `(address, time)` → 0 and a challenge taken from the client's buckets, or
// the seconds until it may have one.
export function challengeLimiter() {
  const limiter = bucketLimiter({ tiers: CHALLENGES });
  return (address, time) => takeAll([limiter], address, time);
}

// The answer to a client told to wait `seconds` for its next challenge.
export function busy(res, seconds) {
  res.writeHead(429, { "Content-Type": "application/json", "Retry-After": String(seconds) });
  res.end(JSON.stringify({ error: "busy", retry_after: seconds }));
}

// The same answer for a browser loading a page, which would otherwise show
// the JSON as the page: a short page saying the wallet is busy, which the
// browser loads again by itself after `seconds` (the Refresh header, and the
// same in the page for a browser that ignores it), at the address it asked
// for. It runs no script and loads nothing. A page load is a GET the browser
// marks as a document, or, from one that sends no such mark, a GET that
// accepts HTML.
const loadsPage = (req) =>
  req.method === "GET" &&
  (req.headers["sec-fetch-dest"] === undefined
    ? (req.headers.accept ?? "").includes("text/html")
    : req.headers["sec-fetch-dest"] === "document");

export function busyAnswer(req, res, seconds) {
  if (!loadsPage(req)) return busy(res, seconds);
  res.writeHead(429, {
    "Content-Type": "text/html; charset=utf-8",
    "Retry-After": String(seconds),
    Refresh: String(seconds),
    "Cache-Control": "no-store",
    "Content-Security-Policy": "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'",
    "X-Frame-Options": "DENY",
    "X-Content-Type-Options": "nosniff",
    "Referrer-Policy": "no-referrer",
  });
  res.end(`<!doctype html>
<html lang="en">
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="color-scheme" content="light dark">
<meta http-equiv="refresh" content="${seconds}">
<title>Shielded CSV wallet</title>
<style>body{font:16px/1.5 system-ui,sans-serif;margin:20vh auto 0;max-width:22em;padding:0 1.5em;text-align:center}</style>
<h1>The wallet is busy</h1>
<p>Too many requests are coming from your network right now. This page will try again by itself in ${seconds} ${seconds === 1 ? "second" : "seconds"}.</p>
</html>
`);
}

// `overloaded` says the server has more challenges waiting to be made than it
// makes in a couple of seconds: everyone is then told to wait (`busy`) rather
// than held until their requests time out.
export function createAdmissionHandler({ welcomeEnabled, solvedOnce, welcome, createChallenge, trustProxy = false, now = Date.now, intel = () => ({ flagged: false, asn: null }), overloaded = () => false }) {
  const addressKey = crypto.randomBytes(32);
  const challengeWait = challengeLimiter();
  // Per tier (the address tiers, then the operator's): keyed prefix →
  // { count, at }, `at` the start of the hour the count last fell in.
  const tiers = [...TIERS, OPERATOR];
  const counts = tiers.map(() => new Map());
  const pruned = tiers.map(() => 0);
  let backlog = { queued: 0, at: -Infinity };
  // When the latest SURGE_RATE new welcomes were paid, oldest first.
  const paid = [];
  // Initial requests admitted today, so a lost reply replays its result.
  let requests = { day: "", map: new Map() };

  function current(tier, key, time) {
    const entry = key && counts[tier].get(key);
    if (!entry) return { count: 0, at: time };
    const hours = Math.floor((time - entry.at) / HOUR);
    return hours ? { count: Math.max(0, entry.count - hours), at: entry.at + hours * HOUR } : entry;
  }

  // The keys a client counts under, one per tier, the operator's only for a
  // flagged address. Past MAX_CLIENTS, after dropping counts that fell to
  // zero (at most once a minute), a new client shares the tier's overflow
  // count, so a full table raises levels rather than freeing them.
  function keysOf(address, { flagged, asn }, time) {
    const names = [...TIERS.map((tier) => clientPrefix(address, tier)), flagged ? `AS${asn ?? "?"}` : null];
    return names.map((name, i) => {
      if (name === null) return null;
      const key = crypto.createHmac("sha256", addressKey).update(name).digest("base64");
      const map = counts[i];
      if (map.has(key) || map.size < MAX_CLIENTS) return key;
      if (time - pruned[i] > 60_000) {
        pruned[i] = time;
        for (const k of map.keys()) if (current(i, k, time).count === 0) map.delete(k);
        if (map.size < MAX_CLIENTS) return key;
      }
      return "overflow";
    });
  }

  function required(keys, retry, time) {
    const busy = backlog.queued > SURGE_BACKLOG && time - backlog.at < SURGE_FOR;
    const sustained = paid.length === SURGE_RATE && time - paid[0] < HOUR;
    const surge = busy || sustained ? SURGE_LEVEL : 0;
    const flagged = keys[TIERS.length] ? FLAGGED_LEVEL : 0;
    const tierLevels = tiers.map((tier, i) => (keys[i] ? tierLevel(current(i, keys[i], time).count, tier) : 0));
    const level = Math.max(surge, flagged, retry ? 1 : 0, ...tierLevels);
    return Math.min(level, MAX_LEVEL);
  }

  function add(keys, delta, time) {
    keys.forEach((key, i) => {
      if (!key) return;
      const { count, at } = current(i, key, time);
      const next = Math.max(0, count + delta);
      if (next) counts[i].set(key, { count: next, at: count ? at : time });
      else counts[i].delete(key);
    });
  }

  return async function create(req, res, retry = false) {
    // A JSON body needs a CORS preflight, which this server never grants, so
    // another site cannot spend a visitor's admissions.
    if (req.headers["content-type"] !== "application/json") return json(res, 415, {});
    if (retry && !welcomeEnabled) return json(res, 503, { welcome: false, error: "disabled" });
    const body = await readJson(req);
    if (retry && typeof body?.request !== "string") return json(res, 400, { welcome: false, error: "request" });
    const day = new Date(now()).toISOString().slice(0, 10);
    if (requests.day !== day) requests = { day, map: new Map() };
    // Initial-create retries reuse the original result, not another listener
    // submission. Re-delivery uses /welcome-retry and its own captcha.
    const requestKey = !retry && welcomeEnabled && typeof body?.request === "string"
      ? crypto.createHmac("sha256", addressKey).update(body.request).digest("base64") : null;
    const admitted = () => requestKey && requests.map.has(requestKey);
    const replay = async () => {
      const { queued, recovery, ...answer } = await requests.map.get(requestKey);
      return json(res, 200, answer);
    };
    if (admitted()) return replay();
    const address = clientAddress(req, trustProxy);
    const keys = keysOf(address, intel(address), now());
    const level = required(keys, retry, now());
    if (level > 0) {
      // The level a challenge was made for is signed into it: one made for a
      // lower level than is now required is answered with a new challenge
      // before its solution is checked.
      const signed = body?.challenge?.parameters?.data?.level;
      const enough = Number.isInteger(signed) && signed >= level;
      // Verification yields: recheck what it may have changed, then reserve
      // with no await between the check and the count.
      if (!(enough && (await solvedOnce(body))) || signed < required(keys, retry, now())) {
        if (admitted()) return replay();
        // Told to wait for the server first, so as not to spend a token.
        if (overloaded()) return busy(res, 2);
        const wait = challengeWait(address, now());
        if (wait) return busy(res, wait);
        const challenge = await createChallenge(required(keys, retry, now()));
        // Never challenge an initial request admitted meanwhile.
        if (admitted()) return replay();
        return json(res, 200, { challenge });
      }
    }
    // Verification yields, and only its failure looks again above: an
    // initial request admitted meanwhile shares that result here, so the
    // listener is asked once for it.
    if (admitted()) return replay();
    // The level asked of this client now, before this admission counts: the
    // faucet pays the welcomes asked the lowest first.
    const asked = required(keys, retry, now());
    add(keys, 1, now());
    const result = welcome(body?.request, asked);
    if (requestKey && requests.map.size < MAX_REQUESTS) requests.map.set(requestKey, result);
    const { queued, recovery, ...answer } = await result;
    // The backlog is read from a new welcome's answer only: a recovery
    // states no queue depth (the faucet answers it `queued: 0`), and would
    // otherwise switch the surge off under a long queue. Nor does a full
    // recovery queue (`recovery`), which is not the welcome queue.
    if (answer.payment_status === "new" && Number.isInteger(queued)) backlog = { queued, at: now() };
    else if (answer.error === "full" && !recovery) backlog = { queued: Infinity, at: now() };
    // Only a new payout counts: a refusal or a recovery pays no coins. With
    // no faucet the admission is the coins (minted in the browser). A request
    // the faucet cannot pay counts all the same, so a client cannot send
    // garbage to the faucet over and over without work.
    // Only new payouts make the rate the surge watches.
    if (welcomeEnabled && answer.payment_status === "new") {
      if (paid.push(now()) > SURGE_RATE) paid.shift();
    } else if (welcomeEnabled && answer.error !== "request") add(keys, -1, now());
    json(res, 200, answer);
  };
}

// Request budgets for the whole server (server.js): every request a client
// sends takes a token from token buckets kept per client (`bucketLimiter`),
// checked before anything else is done for it, so an address sending far
// more than a wallet does is answered `busy` (429 with `Retry-After`) at
// once. The budgets sit in front of the server's other limits (the proof of
// work and challenge limits above, the welcome-status and report caps), which
// still apply to whatever gets through.
//
// Each budget counts in two tiers, as the admission counts and challenge
// limits do: a client's address (an IPv4 address or IPv6 /64) and its
// network (an IPv4 /24 or IPv6 /48, so a block of addresses is not many
// clients). A request must fit both tiers of every budget that covers it.
// `budgetTiers` takes `[burst, refilled per minute]` for the address, then
// the network.
const budgetTiers = ([burst, perMinute], [networkBurst, networkPerMinute]) => [
  { v4: 32, v6: 64, burst, perMinute },
  { v4: 24, v6: 48, burst: networkBurst, perMinute: networkPerMinute },
];
export const BUDGETS = {
  // Every request: 600 then 2 a second per address, 2400 then 8 a second
  // per network. A page load fetches a few dozen files, and a wallet open in
  // a tab asks for little else.
  general: budgetTiers([600, 120], [2400, 480]),
  // The routes that admit a wallet, look up a welcome or file a report, each
  // of which may make a challenge or reach the faucet or GitHub: 30 then 6 a
  // minute per address, 120 then 24 a minute per network.
  admission: budgetTiers([30, 6], [120, 24]),
  // Milestone posts, which a browser sends at most four of, once each: 20
  // then 20 an hour per address, 100 then 100 an hour per network.
  milestones: budgetTiers([20, 20 / 60], [100, 100 / 60]),
};

const ADMISSION = new Set(["/create", "/welcome-retry", "/welcome-status", "/report", "/report/challenge"]);

// Clients held at most, per tier of each budget.
const BUDGET_CLIENTS = 50_000;

const LOOPBACK = ["127.0.0.1", "::1", "::ffff:127.0.0.1"];

// The address a request is counted under, or null for one not limited. It is
// the client's address as `clientAddress` reads it: behind Caddy on this
// host (`trustProxy`, from `TRUST_PROXY=loopback`) the last address of
// X-Forwarded-For, else the connection's. Behind Caddy, a loopback peer with
// no usable forwarded address is a process on this host reaching the server
// directly, and is not limited. Without `trustProxy` every peer is limited by
// its own address, loopback included.
function budgetAddress(req, trustProxy) {
  const peer = req.socket?.remoteAddress;
  if (trustProxy && LOOPBACK.includes(peer)) {
    const forwarded = req.headers["x-forwarded-for"]?.split(",").at(-1)?.trim();
    return net.isIP(forwarded ?? "") ? forwarded : null;
  }
  // A connection already gone has no address left to count.
  return typeof peer === "string" && peer ? peer : null;
}

// `(req, pathname)` → 0 with a token taken from every budget covering the
// request, or the whole seconds (at least 1) until it would fit, with no
// token taken from any. `enabled: false` (`REQUEST_LIMITS=off`) limits
// nothing. The buckets live in memory only, by keyed hash of the prefix
// (`bucketLimiter`); nothing about a client is logged or written anywhere.
//
// A full table (`maxClients` in one tier) leaves a client it cannot hold
// unlimited at that tier, rather than sharing one bucket among all of them as
// the challenge limits do: a shared bucket here would refuse page loads to
// every new visitor once the table filled.
export function requestBudget({ enabled = true, trustProxy = false, maxClients = BUDGET_CLIENTS, now = Date.now } = {}) {
  if (!enabled) return () => 0;
  const limiter = (budget) => bucketLimiter({ tiers: budget, maxClients, overflow: "open" });
  const general = limiter(BUDGETS.general);
  const admission = limiter(BUDGETS.admission);
  const milestones = limiter(BUDGETS.milestones);
  return (req, pathname) => {
    const address = budgetAddress(req, trustProxy);
    if (address === null) return 0;
    const covering = [general];
    if (req.method === "POST" && ADMISSION.has(pathname)) covering.push(admission);
    if (req.method === "POST" && pathname.startsWith("/metrics/")) covering.push(milestones);
    return takeAll(covering, address, now());
  };
}
