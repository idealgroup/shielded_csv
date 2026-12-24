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
// MAX_LEVEL. A client counts in two tiers, its own address (an IPv4 address
// or IPv6 /64) and its network (an IPv4 /24 or IPv6 /48, so a block of
// addresses is not many clients), and the higher tier's level applies. A
// count falls by one each hour. With a faucet, a client also has hard caps
// on new welcomes (CAPS, below), past which it is refused. Counts are kept
// in memory by a keyed hash of the prefix (the key is made at start and
// never stored), never the address itself.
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
const DAY = 24 * HOUR;
// Hard caps on the new welcomes (the faucet's `payment_status: "new"`) a
// client is paid, per hour and per day, under the same keyed prefixes as
// its levels: past any one of them the client is answered `limit` before a
// challenge is made or checked, so it costs no derivation and no work, and
// a bot farming welcomes from one address or block is stopped, not only
// slowed. They are fixed windows: a key's hour (day) starts at its first new
// welcome counted and ends an hour (a day) later, when the key counts from
// zero again, so up to twice a cap can pass across a window's end. An
// address flagged as hosting, VPN or Tor has the tighter caps of
// `flaggedAddress`, and counts under its operator too. With no faucet there
// are no caps: the admission is the coins minted in the browser, and it
// stays paced by proof of work alone.
export const CAPS = {
  address: { hour: 3, day: 10 },
  network: { hour: 10, day: 30 },
  flaggedAddress: { hour: 1, day: 2 },
  operator: { hour: 5, day: 20 },
};
// The caps of each tier of `keysOf`: address, network, operator.
const TIER_CAPS = [CAPS.address, CAPS.network, CAPS.operator];
const WINDOWS = [["hour", HOUR], ["day", DAY]];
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
// Counts kept at most; past it, untracked clients share one count (and one
// set of caps) per tier.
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
// than held until their requests time out. `welcomeKnown(request)` asks the
// faucet, read-only, whether it has paid `request` or holds its welcome in
// its queue (true or false; it throws when the faucet cannot be asked): a
// client at its caps may still retry a welcome it was paid, to recover its
// proof, or one still queued, and is looked up once it has solved the
// retry's challenge.
export function createAdmissionHandler({ welcomeEnabled, solvedOnce, welcome, createChallenge, trustProxy = false, now = Date.now, intel = () => ({ flagged: false, asn: null }), overloaded = () => false, welcomeKnown = async () => false }) {
  const addressKey = crypto.randomBytes(32);
  const challengeWait = challengeLimiter();
  // Per tier (the address tiers, then the operator's): keyed prefix →
  // { count, at, hour, day }, `at` the start of the hour the count last fell
  // in, `hour` and `day` the caps' windows, `{ n, at }`: the new welcomes
  // counted in the window and when it started.
  const tiers = [...TIERS, OPERATOR];
  const counts = tiers.map(() => new Map());
  const pruned = tiers.map(() => 0);
  let backlog = { queued: 0, at: -Infinity };
  // When the latest SURGE_RATE new welcomes were paid, oldest first.
  const paid = [];
  // Initial requests admitted today, so a lost reply replays its result, and
  // the requests (initial or retried) the faucet accepted today, by keyed
  // hash; `takenBefore` holds the day before's, so a request is known for a day
  // at least. A capped client's retry of a known request is a recovery.
  let requests = { day: "", map: new Map(), taken: new Set() };
  let takenBefore = new Set();
  // Admission counts for the operator's monitor (`stats()`, served as
  // `GET /metrics/admission`): the current and the previous whole clock hour
  // (UTC), in memory only, so a restart starts them at zero. Each hour holds
  // its `requests`, `welcomed`, `refused` and `challenged`, and `top`, the
  // most requests one network (an IPv4 /24 or IPv6 /48) made in it. The
  // current hour's requests per network are counted by keyed hash in
  // `networks`, at most MAX_CLIENTS of them (past that, new networks share
  // one count), and dropped when the hour ends: only the busiest network's
  // share leaves the handler, never which network it is.
  const started = now();
  const blankHour = () => ({ requests: 0, welcomed: 0, refused: 0, challenged: 0, top: 0 });
  const hourOf = (time) => Math.floor(time / HOUR) * HOUR;
  let hours = { at: hourOf(started), current: blankHour(), previous: blankHour() };
  let networks = new Map();

  // Move the counts on to the hour `time` falls in: the hour just ended
  // becomes the previous one, and one longer gone is an empty hour.
  function roll(time) {
    const at = hourOf(time);
    if (at === hours.at) return;
    hours = { at, current: blankHour(), previous: at - hours.at === HOUR ? hours.current : blankHour() };
    networks = new Map();
  }

  function tally(kind) {
    roll(now());
    hours.current[kind] += 1;
  }

  function tallyRequest(address) {
    roll(now());
    const hour = hours.current;
    hour.requests += 1;
    let key = crypto.createHmac("sha256", addressKey).update(clientPrefix(address, TIERS[1])).digest("base64");
    if (!networks.has(key) && networks.size >= MAX_CLIENTS) key = "overflow";
    const count = (networks.get(key) ?? 0) + 1;
    networks.set(key, count);
    hour.top = Math.max(hour.top, count);
  }

  // `{ hour, current, previous }`: `hour` the current hour's start, and per
  // hour `since`, the later of its start and this handler's (a `since` after
  // its start means the server was not counting all of it; the previous
  // hour's at or after `hour`, none of it), the four counts, and
  // `top_network_share`, the busiest network's fraction of the requests
  // (two decimals; 0 with none). Times are ISO 8601 in UTC.
  function stats() {
    roll(now());
    const iso = (time) => new Date(time).toISOString();
    const view = ({ top, ...counts }, start) => ({
      since: iso(Math.max(start, started)),
      ...counts,
      top_network_share: counts.requests ? Math.round((top / counts.requests) * 100) / 100 : 0,
    });
    return { hour: iso(hours.at), current: view(hours.current, hours.at), previous: view(hours.previous, hours.at - HOUR) };
  }

  function current(tier, key, time) {
    const entry = key && counts[tier].get(key);
    if (!entry) return { count: 0, at: time };
    const hours = Math.floor((time - entry.at) / HOUR);
    return hours ? { count: Math.max(0, entry.count - hours), at: entry.at + hours * HOUR } : entry;
  }

  // The new welcomes counted in one of an entry's windows, 0 once it ended.
  const used = (entry, [name, length], time) => (entry?.[name] && time - entry[name].at < length ? entry[name].n : 0);

  // Whether a key still holds anything: a count not fallen to zero, or a
  // window still open with a welcome in it.
  function held(tier, key, time) {
    const entry = counts[tier].get(key);
    return current(tier, key, time).count > 0 || WINDOWS.some((window) => used(entry, window, time) > 0);
  }

  // The keys a client counts under, one per tier, the operator's only for a
  // flagged address. Past MAX_CLIENTS, after dropping keys that hold nothing
  // (at most once a minute), a new client shares the tier's overflow count
  // and caps, so a full table raises levels and tightens caps rather than
  // freeing them.
  function keysOf(address, { flagged, asn }, time) {
    const names = [...TIERS.map((tier) => clientPrefix(address, tier)), flagged ? `AS${asn ?? "?"}` : null];
    return names.map((name, i) => {
      if (name === null) return null;
      const key = crypto.createHmac("sha256", addressKey).update(name).digest("base64");
      const map = counts[i];
      if (map.has(key) || map.size < MAX_CLIENTS) return key;
      if (time - pruned[i] > 60_000) {
        pruned[i] = time;
        for (const k of map.keys()) if (!held(i, k, time)) map.delete(k);
        if (map.size < MAX_CLIENTS) return key;
      }
      return "overflow";
    });
  }

  // Whether the client is at any of its caps. Its keys hold the operator's
  // only for a flagged address, whose own caps are then the tighter ones.
  function capped(keys, time) {
    const flagged = Boolean(keys[TIERS.length]);
    return keys.some((key, i) => {
      if (!key) return false;
      const caps = i === 0 && flagged ? CAPS.flaggedAddress : TIER_CAPS[i];
      const entry = counts[i].get(key);
      return WINDOWS.some((window) => used(entry, window, time) >= caps[window[0]]);
    });
  }

  // Count a welcome in each of the client's windows, opening any that ended;
  // what `release` needs to take it out of the same windows again.
  function reserve(keys, time) {
    return keys.flatMap((key, i) => {
      if (!key) return [];
      const entry = { ...(counts[i].get(key) ?? { count: 0, at: time }) };
      for (const window of WINDOWS) {
        const [name] = window;
        entry[name] = used(entry, window, time) ? { n: entry[name].n + 1, at: entry[name].at } : { n: 1, at: time };
      }
      counts[i].set(key, entry);
      return [{ tier: i, key, hour: entry.hour.at, day: entry.day.at }];
    });
  }

  // Take a reserved welcome back out of the windows it was counted in; a
  // window that has started again since holds none of it.
  function release(reserved, time) {
    for (const { tier, key, ...starts } of reserved) {
      const entry = counts[tier].get(key);
      if (!entry) continue;
      const next = { ...entry };
      for (const [name] of WINDOWS) {
        if (next[name]?.at === starts[name]) next[name] = { n: Math.max(0, next[name].n - 1), at: next[name].at };
      }
      counts[tier].set(key, next);
      if (!held(tier, key, time)) counts[tier].delete(key);
    }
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
      counts[i].set(key, { ...counts[i].get(key), count: next, at: count ? at : time });
      if (!held(i, key, time)) counts[i].delete(key);
    });
  }

  async function create(req, res, retry = false) {
    // A JSON body needs a CORS preflight, which this server never grants, so
    // another site cannot spend a visitor's admissions.
    if (req.headers["content-type"] !== "application/json") return json(res, 415, {});
    if (retry && !welcomeEnabled) return json(res, 503, { welcome: false, error: "disabled" });
    const body = await readJson(req);
    if (retry && typeof body?.request !== "string") return json(res, 400, { welcome: false, error: "request" });
    const day = new Date(now()).toISOString().slice(0, 10);
    if (requests.day !== day) {
      takenBefore = requests.taken;
      requests = { day, map: new Map(), taken: new Set() };
    }
    // Initial-create retries reuse the original result, not another listener
    // submission. Re-delivery uses /welcome-retry and its own captcha.
    const requestHash = welcomeEnabled && typeof body?.request === "string"
      ? crypto.createHmac("sha256", addressKey).update(body.request).digest("base64") : null;
    const requestKey = retry ? null : requestHash;
    const admitted = () => requestKey && requests.map.has(requestKey);
    const replay = async () => {
      const { queued, recovery, ...answer } = await requests.map.get(requestKey);
      return json(res, 200, answer);
    };
    // A repeated initial request gets its first answer, caps or not.
    if (admitted()) return replay();
    const address = clientAddress(req, trustProxy);
    tallyRequest(address);
    const keys = keysOf(address, intel(address), now());
    const limited = () => {
      tally("refused");
      return json(res, 200, { welcome: false, error: "limit" });
    };
    // A client at its caps is refused before any challenge is made or
    // checked. Its retry is not refused at once: it may be for a welcome
    // the faucet already took, whose recovery (`pending`, `redelivering`)
    // never counts. One the faucet took through this server in the last day
    // or so is `recovering`, spared the caps' checks below; any other is
    // looked up at the faucet (`unknown`), but only once its challenge is
    // solved, so the lookup costs the work any status lookup does.
    let recovering = false;
    let unknown = false;
    if (welcomeEnabled && capped(keys, now())) {
      if (!retry) return limited();
      if (requests.taken.has(requestHash) || takenBefore.has(requestHash)) recovering = true;
      else unknown = true;
    }
    // Whether the client has reached a cap since it was last looked at.
    const over = () => welcomeEnabled && !recovering && !unknown && capped(keys, now());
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
        // Others' welcomes may have filled a cap meanwhile.
        if (over()) return limited();
        // Told to wait for the server first, so as not to spend a token.
        if (overloaded()) return busy(res, 2);
        const wait = challengeWait(address, now());
        if (wait) return busy(res, wait);
        const challenge = await createChallenge(required(keys, retry, now()));
        // Never challenge an initial request admitted meanwhile.
        if (admitted()) return replay();
        tally("challenged");
        return json(res, 200, { challenge });
      }
    }
    // A capped client's retry the server does not know, its challenge
    // solved: a welcome the faucet has paid or still has queued goes on as a
    // recovery, any other would be a new payout and is refused.
    if (unknown) {
      const known = await welcomeKnown(body.request).then(Boolean, () => null);
      if (known === null) return json(res, 200, { welcome: false, error: "unavailable" });
      if (!known) return limited();
      recovering = true;
    }
    // Verification yields, and only its failure looks again above: an
    // initial request admitted meanwhile shares that result here, so the
    // listener is asked once for it.
    if (admitted()) return replay();
    // The caps are checked last here, and the welcome counted in them with
    // no await in between, so concurrent requests cannot pass a cap.
    if (over()) return limited();
    // The level asked of this client now, before this admission counts: the
    // faucet pays the welcomes asked the lowest first.
    const asked = required(keys, retry, now());
    add(keys, 1, now());
    const reserved = welcomeEnabled ? reserve(keys, now()) : [];
    const result = welcome(body?.request, asked);
    if (requestKey && requests.map.size < MAX_REQUESTS) requests.map.set(requestKey, result);
    const { queued, recovery, ...answer } = await result;
    // The backlog is read from a new welcome's answer only: a recovery
    // states no queue depth (the faucet answers it `queued: 0`), and would
    // otherwise switch the surge off under a long queue. Nor does a full
    // recovery queue (`recovery`), which is not the welcome queue.
    if (answer.payment_status === "new" && Number.isInteger(queued)) backlog = { queued, at: now() };
    else if (answer.error === "full" && !recovery) backlog = { queued: Infinity, at: now() };
    // Only a new payout counts, in the levels and the caps alike: a refusal
    // or a recovery pays no coins. With no faucet the admission is the coins
    // (minted in the browser). A request the faucet cannot pay counts all
    // the same, so a client cannot send garbage to the faucet over and over
    // without work.
    // Only new payouts make the rate the surge watches.
    if (welcomeEnabled && answer.payment_status === "new") {
      tally("welcomed");
      if (paid.push(now()) > SURGE_RATE) paid.shift();
    } else if (welcomeEnabled && answer.error !== "request") {
      add(keys, -1, now());
      release(reserved, now());
    }
    if (requestHash && answer.welcome === true && requests.taken.size < MAX_REQUESTS) requests.taken.add(requestHash);
    json(res, 200, answer);
  }
  create.stats = stats;
  return create;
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
  // of which may make a challenge or reach the faucet or GitHub: 60 then 60 a
  // minute per address, 240 then 240 a minute per network. A creation asked
  // for a challenge takes at least two posts (one answered the challenge, one
  // with its solution) and welcome lookups besides, so this is set well above CHALLENGES: people
  // creating wallets behind one shared address meet the challenge limits
  // first, not this.
  admission: budgetTiers([60, 60], [240, 240]),
  // Milestone posts, which a browser sends at most four of, once each unless
  // refused: 20 then 20 an hour per address, 100 then 100 an hour per network.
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
