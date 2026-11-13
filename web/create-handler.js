// Shared /create and /welcome-retry admission handler. Each instance owns its
// daily counters and cached initial results. Crypto verification, challenge
// generation and listener submission are injected asynchronous boundaries.
import crypto from "node:crypto";
import net from "node:net";

// Wallet creations: a new wallet starts with coins, minted in the browser
// or, with a faucet, paid by it, so the first FREE_CREATES a client makes in
// a UTC day are free and each one after needs an ALTCHA proof-of-work
// captcha solved. Kept in memory by a keyed hash of the client's address
// (the key is made at start and never stored), never the address itself,
// for at most MAX_CREATORS clients a day; any client beyond those needs the
// captcha.
const FREE_CREATES = 3;
const MAX_CREATORS = 100_000;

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

export function json(res, status, data) {
  res.writeHead(status, { "Content-Type": "application/json" });
  res.end(JSON.stringify(data));
}

export function createAdmissionHandler({ welcomeEnabled, solvedOnce, welcome, createChallenge }) {
  const addressKey = crypto.randomBytes(32);
  let creators = { day: "", counts: new Map(), requests: new Map() };
  return async function create(req, res, retry = false) {
    // A JSON body needs a CORS preflight, which this server never grants, so
    // another site cannot spend a visitor's free creates.
    if (req.headers["content-type"] !== "application/json") return json(res, 415, {});
    if (retry && !welcomeEnabled) return json(res, 503, { welcome: false, error: "disabled" });
    const body = await readJson(req);
    if (retry && typeof body?.request !== "string") return json(res, 400, { welcome: false, error: "request" });
    const day = new Date().toISOString().slice(0, 10);
    if (creators.day !== day) creators = { day, counts: new Map(), requests: new Map() };
    // Initial-create retries reuse the original result, not another listener
    // submission. Re-delivery uses /welcome-retry and its own captcha.
    const requestKey = !retry && welcomeEnabled && typeof body?.request === "string"
      ? crypto.createHmac("sha256", addressKey).update(body.request).digest("base64") : null;
    const admitted = () => requestKey && creators.requests.has(requestKey);
    const client = crypto.createHmac("sha256", addressKey).update(clientKey(clientAddress(req))).digest("base64");
    const made = creators.counts.get(client) ?? 0;
    if (admitted()) {
      // Replay the first result below, even if its HTTP reply was lost.
    } else if (!retry && made < FREE_CREATES && (made > 0 || creators.counts.size < MAX_CREATORS)) {
      creators.counts.set(client, made + 1);
    } else if (!(await solvedOnce(body)) && !admitted()) {
      // Verification yields; another submission may have admitted this request.
      const challenge = await createChallenge();
      // Generation also yields. Never challenge an initial request admitted
      // while we were generating its replacement challenge.
      if (!admitted()) return json(res, 200, { challenge });
    }
    // Another request may have completed admission while verification or
    // challenge generation yielded. Share its result, including refusals; a
    // failed initial welcome must use challenged recovery to try the listener.
    if (admitted()) return json(res, 200, await creators.requests.get(requestKey));
    const result = welcome(body?.request);
    if (requestKey && creators.requests.size < MAX_CREATORS) creators.requests.set(requestKey, result);
    json(res, 200, await result);
  };
}
