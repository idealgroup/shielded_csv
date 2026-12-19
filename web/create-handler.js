// The admission handlers: /create and /welcome-retry's, and /sign-in-pass's.
// Each instance owns its client counters (and /create's its cached initial
// results). Crypto verification, challenge generation and listener
// submission are injected asynchronous boundaries.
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
// Campaign sign-ins at the faucet climb the same ladder (TIERS, OPERATOR,
// FLAGGED_LEVEL, MAX_LEVEL) with counts of their own: a wallet made does
// not raise what its first sign-in costs, nor a sign-in what a wallet
// costs. The faucet starts a sign-in only with a one-time pass, which this
// server asks it for once the work asked is done (`createSignInPassHandler`).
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
  const key = crypto.randomBytes(32);
  const buckets = CHALLENGES.map(() => new Map());
  const pruned = CHALLENGES.map(() => 0);
  return (address, time) => {
    const states = CHALLENGES.map((limit, i) => {
      let name = crypto.createHmac("sha256", key).update(clientPrefix(address, limit)).digest("base64");
      const map = buckets[i];
      if (!map.has(name) && map.size >= MAX_CLIENTS) {
        if (time - pruned[i] > 60_000) {
          pruned[i] = time;
          // A bucket refilled to its burst is the same as none.
          for (const [k, { tokens, at }] of map) {
            if (tokens + ((time - at) * limit.perMinute) / 60_000 >= limit.burst) map.delete(k);
          }
        }
        if (map.size >= MAX_CLIENTS) name = "overflow";
      }
      const entry = map.get(name) ?? { tokens: limit.burst, at: time };
      const tokens = Math.min(limit.burst, entry.tokens + ((time - entry.at) * limit.perMinute) / 60_000);
      return { map, name, tokens, limit };
    });
    const wait = Math.max(0, ...states.map(({ tokens, limit }) => (tokens >= 1 ? 0 : ((1 - tokens) * 60_000) / limit.perMinute)));
    if (wait) return Math.ceil(wait / 1000);
    for (const { map, name, tokens } of states) map.set(name, { tokens: tokens - 1, at: time });
    return 0;
  };
}

// The answer to a client told to wait `seconds` for its next challenge.
export function busy(res, seconds) {
  res.writeHead(429, { "Content-Type": "application/json", "Retry-After": String(seconds) });
  res.end(JSON.stringify({ error: "busy", retry_after: seconds }));
}

// A client's admissions, counted on the ladder: per address and network
// (TIERS) and, for a flagged address, per network operator (OPERATOR), each
// count falling by one an hour. Kept by a keyed hash of the prefix (the key
// is made here and never stored), never the address itself.
function admissionCounts() {
  const addressKey = crypto.randomBytes(32);
  // Per tier (the address tiers, then the operator's): keyed prefix →
  // { count, at }, `at` the start of the hour the count last fell in.
  const tiers = [...TIERS, OPERATOR];
  const counts = tiers.map(() => new Map());
  const pruned = tiers.map(() => 0);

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

  // The level asked of a client counting under `keys`: the highest of its
  // tiers', FLAGGED_LEVEL for a flagged address, and `floor`, at most
  // MAX_LEVEL.
  function level(keys, time, floor = 0) {
    const flagged = keys[TIERS.length] ? FLAGGED_LEVEL : 0;
    const tierLevels = tiers.map((tier, i) => (keys[i] ? tierLevel(current(i, keys[i], time).count, tier) : 0));
    return Math.min(Math.max(floor, flagged, ...tierLevels), MAX_LEVEL);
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

  return { keysOf, level, add };
}

// `overloaded` says the server has more challenges waiting to be made than it
// makes in a couple of seconds: everyone is then told to wait (`busy`) rather
// than held until their requests time out.
export function createAdmissionHandler({ welcomeEnabled, solvedOnce, welcome, createChallenge, trustProxy = false, now = Date.now, intel = () => ({ flagged: false, asn: null }), overloaded = () => false }) {
  const challengeWait = challengeLimiter();
  const counts = admissionCounts();
  // Keys the initial requests remembered below.
  const addressKey = crypto.randomBytes(32);
  let backlog = { queued: 0, at: -Infinity };
  // When the latest SURGE_RATE new welcomes were paid, oldest first.
  const paid = [];
  // Initial requests admitted today, so a lost reply replays its result.
  let requests = { day: "", map: new Map() };

  function required(keys, retry, time) {
    const busy = backlog.queued > SURGE_BACKLOG && time - backlog.at < SURGE_FOR;
    const sustained = paid.length === SURGE_RATE && time - paid[0] < HOUR;
    const surge = busy || sustained ? SURGE_LEVEL : 0;
    return counts.level(keys, time, Math.max(surge, retry ? 1 : 0));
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
    const keys = counts.keysOf(address, intel(address), now());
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
    counts.add(keys, 1, now());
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
    } else if (welcomeEnabled && answer.error !== "request") counts.add(keys, -1, now());
    json(res, 200, answer);
  };
}

// `POST /sign-in-pass`: a one-time pass for a campaign sign-in at the faucet,
// given once the client has done the work its sign-ins ask (the ladder
// above, with counts of their own and no surge), so running many accounts
// through from one address, network or provider costs work as making many
// wallets does. `{ challenge }` to solve and send back as `{ challenge,
// solution }`, `{ pass }` once it is done or none is asked, or `{ pass:
// null }` where the faucet asks for none (`enabled` false: no faucet here;
// or `grant` answers null). `grant` asks the faucet for a pass: a string,
// null, or a throw when it cannot be reached, answered `503 { error:
// "unavailable" }` and counting nothing. The count goes up with each pass
// given. `solvedOnce` checks solutions signed for this purpose alone, so a
// solution made for another (a wallet's creation, a report) is no use here.
export function createSignInPassHandler({ enabled, solvedOnce, grant, createChallenge, trustProxy = false, now = Date.now, intel = () => ({ flagged: false, asn: null }), overloaded = () => false }) {
  const challengeWait = challengeLimiter();
  const counts = admissionCounts();
  return async function signInPass(req, res) {
    if (req.headers["content-type"] !== "application/json") return json(res, 415, {});
    if (!enabled) return json(res, 200, { pass: null });
    const body = await readJson(req);
    const address = clientAddress(req, trustProxy);
    const keys = counts.keysOf(address, intel(address), now());
    const level = counts.level(keys, now());
    if (level > 0) {
      const signed = body?.challenge?.parameters?.data?.level;
      const enough = Number.isInteger(signed) && signed >= level;
      // As /create: verification yields, so the level is read again after
      // it, and the count is reserved with no await in between.
      if (!(enough && (await solvedOnce(body))) || signed < counts.level(keys, now())) {
        if (overloaded()) return busy(res, 2);
        const wait = challengeWait(address, now());
        if (wait) return busy(res, wait);
        return json(res, 200, { challenge: await createChallenge(counts.level(keys, now())) });
      }
    }
    counts.add(keys, 1, now());
    let pass;
    try {
      pass = await grant();
    } catch {
      pass = undefined;
    }
    // Only a pass given counts.
    if (typeof pass !== "string") counts.add(keys, -1, now());
    if (pass === undefined) return json(res, 503, { error: "unavailable" });
    json(res, 200, { pass });
  };
}
