// Public withdrawal discovery only. The two providers run independently.
// Their claims, tokens, pending payouts and refunds never pass through here.
import { ECDH } from "node:crypto";
import { readFile } from "node:fs/promises";
import { createServer } from "node:http";
import { pathToFileURL } from "node:url";

const launchHost = "127.0.0.3";
export const rehearsalHost = "127.0.0.4";
const limit = 64 * 1024; // The wallet's bound for each status.
const digest = /^[a-f0-9]{64}$/;

function requireMatch(ok) {
  if (!ok) throw new Error("Payout configuration does not match the launch network");
}

function checkConfig(wallet, network, policy, rehearsal) {
  const origin = new URL(network.courier).origin;
  if (rehearsal) {
    requireMatch(/^https:\/\/[a-z0-9-]+\.test$/.test(origin)
      && policy.mode === "rehearsal" && policy.opens === policy.closes
      && policy.opens_at === policy.opens + "T08:00:00Z"
      && policy.bitcoin_budget_sats <= 2000 && policy.lightning_budget_sats <= 110);
  } else {
    requireMatch(policy.mode !== "rehearsal" && policy.opens === "2026-12-25"
      && policy.opens_at === "2026-12-25T08:00:00Z");
  }
  requireMatch(origin.startsWith("https://") && network.courier === origin + "/courier"
    && network.withdraw === origin + "/bridge" && network.chain === "main"
    && network.sequencing === "validator" && digest.test(network.validator)
    && digest.test(policy.network_id) && wallet.network_id(network) === policy.network_id
    && digest.test(policy.bridge) && policy.bridge !== network.validator
    && /^0[23][a-f0-9]{96}$/.test(policy.gate_key)
    && digest.test(policy.lightning_recipient) && digest.test(policy.lightning_mailbox)
    && digest.test(policy.lightning_identity)
    && /^bc1[qp][ac-hj-np-z02-9]{38}([ac-hj-np-z02-9]{20})?$/.test(policy.address)
    && [policy.bitcoin_budget_sats, policy.lightning_budget_sats].every(
      amount => Number.isSafeInteger(amount) && amount > 0)
    && policy.epoch === "mainnet-1"
    && typeof wallet.usable_lightning_request === "function");
  if (policy.closes != null) {
    requireMatch(/^\d{4}-\d{2}-\d{2}$/.test(policy.closes) && policy.closes >= policy.opens
      && new Date(policy.closes).toISOString().slice(0, 10) === policy.closes);
  }
  return origin;
}

// What an existing withdrawal needs to recover its gate tokens: the pinned
// acknowledgement key and post gate. These hold while the bridge is paused,
// or changes its terms for new withdrawals.
function checkRecovery(network, policy, status) {
  const { gate } = status;
  requireMatch(status.bridge === policy.bridge && status.network_id === policy.network_id
    && gate.issuer === network.withdraw && gate.epoch === policy.epoch
    && gate.oembed === "https://publish.x.com/oembed" && gate.tokens === 8
    && Array.isArray(gate.require) && gate.require.length === 1 && gate.require[0] === "@ShieldedCSV"
    && gate.key === policy.gate_key);
  // Reject an invalid P-384 point before offering the post gate to a wallet.
  ECDH.convertKey(gate.key, "secp384r1", "hex", "hex", "compressed");
  return { bridge: status.bridge, gate };
}

// The full policy every new withdrawal is offered under.
function checkBridge(wallet, network, policy, origin, status) {
  const { scripts, fees } = status;
  requireMatch(status.opens === policy.opens && status.opens_at === policy.opens_at
    && (status.closes ?? null) === (policy.closes ?? null)
    && wallet.usable_bridge_status(JSON.stringify(status))
    && status.receipt_key === network.validator && status.lightning === origin + "/lightning"
    && status.budget_sats === policy.bitcoin_budget_sats && status.paused == null
    && status.payouts === "broadcast" && status.address === policy.address
    && status.depth === 1 && status.min_value === 800 && status.max_value === 20000
    && scripts.length === 3 && ["p2wpkh", "p2wsh", "p2tr"].every(kind =>
      scripts.includes(kind) && Number.isSafeInteger(fees[kind]) && fees[kind] > 0
      && fees[kind] + (kind === "p2wpkh" ? 294 : 330) <= status.min_value));
}

function checkLightning(wallet, network, policy, status) {
  requireMatch(status.opens === policy.opens && status.opens_at === policy.opens_at
    && (status.closes ?? null) === (policy.closes ?? null)
    && status.network === "bitcoin" && status.paused == null
    && status.budget_sats === policy.lightning_budget_sats && status.daily_sats === 500000
    && status.min_sats === 100 && status.max_sats === 20000
    && status.fee_limit_sats === 10 && status.retry_secs === 600
    && status.courier === network.courier && typeof status.request === "string"
    && wallet.usable_lightning_request(network, status.request));
  // A fresh signature on restart leaves the mailbox, recipient and identity
  // intact. The mailbox commits to both the request signing key and the
  // address. A payout coin pays an address derived from the signed account
  // identity and its note, so the identity is pinned separately.
  const request = wallet.parse_request(network, status.request);
  requireMatch(request.address === policy.lightning_recipient && request.mailbox === policy.lightning_mailbox
    && request.identity === policy.lightning_identity
    && request.amount == null && !request.card && request.courier === network.courier);
}

// Run `check`, or return null if it refuses.
function passes(check) {
  try {
    return check();
  } catch {
    return null;
  }
}

async function read(fetch, host, port, path, signal) {
  const response = await fetch(`http://${host}:${port}/${path}`, { signal, redirect: "error" });
  requireMatch(response.status === 200);
  const chunks = [];
  let size = 0;
  for await (const bytes of response.body) {
    size += bytes.length;
    requireMatch(size <= limit);
    chunks.push(bytes);
  }
  return new TextDecoder("utf-8", { fatal: true }).decode(Buffer.concat(chunks));
}

// A provider's health and parsed status object, each null when unavailable.
async function provider(fetch, host, port) {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), 4000);
  const get = path => read(fetch, host, port, path, controller.signal).catch(() => null);
  try {
    const [health, body] = await Promise.all([get("health"), get("status")]);
    const status = passes(() => JSON.parse(body));
    return {
      healthy: health?.trim() === "OK",
      // Never forward a provider's error body, or log the standing request.
      status: status && typeof status === "object" && !Array.isArray(status) ? status : null,
    };
  } finally {
    clearTimeout(timer);
    controller.abort();
  }
}

// Each provider's status, checked for new payouts (`bridge`, `lightning`)
// and, for the bridge, separately for claim recovery (`recovery`).
function checkProviders(wallet, network, policy, fetch, rehearsal = false) {
  const origin = checkConfig(wallet, network, policy, rehearsal);
  const host = rehearsal ? rehearsalHost : launchHost;
  return async () => {
    const [bitcoin, lightning] = await Promise.all([provider(fetch, host, 9560), provider(fetch, host, 9575)]);
    const open = ({ healthy, status }, check) => healthy && status ? passes(() => {
      check(status);
      requireMatch(Buffer.byteLength(JSON.stringify(status)) <= limit);
      return status;
    }) : null;
    const recovery = bitcoin.status && passes(() => checkRecovery(network, policy, bitcoin.status));
    return {
      recovery,
      bridge: recovery && open(bitcoin, status => checkBridge(wallet, network, policy, origin, status)),
      lightning: open(lightning, status => checkLightning(wallet, network, policy, status)),
    };
  };
}

// The discovery answers: each route's HTTP status and JSON body. Both rails
// open together. A closed bridge still offers claim recovery when its
// pinned key and post gate match. A non-2xx answer is inconclusive to the
// web app, so the bridge route answers 200 with recovery fields or `{}`.
function answer({ recovery, bridge, lightning }) {
  if (bridge && lightning) return { bitcoin: [200, bridge], lightning: [200, lightning] };
  return { bitcoin: [200, recovery ?? {}], lightning: [503, {}] };
}

// The installer's check of the candidate SDK, policy and providers. The
// policy and SDK must always pass. First start requires both providers open.
// A routine upgrade proceeds while a provider is down or paused, as
// discovery then closes new withdrawals: it returns what it would answer.
export async function preflight(wallet, network, policy, mode, fetch = globalThis.fetch) {
  if (mode !== "first" && mode !== "upgrade") throw new Error("Usage: payouts.mjs --check first|upgrade");
  const checked = await checkProviders(wallet, network, policy, fetch)();
  const closed = [
    !checked.bridge && "Bitcoin bridge unavailable or outside the launch policy",
    !checked.lightning && "Lightning service unavailable or outside the launch policy",
  ].filter(Boolean);
  if (!closed.length) return [];
  if (mode === "first") throw new Error(closed.join("; "));
  const { bitcoin, lightning } = answer(checked);
  // Discovery must close both rails to new withdrawals.
  requireMatch(lightning[0] === 503 && !("lightning" in bitcoin[1]));
  return [
    ...closed.map(reason => `${reason}: new withdrawals are closed.`),
    bitcoin[1].gate ? "Claim recovery remains available from the bridge."
      : "The bridge offers no claim recovery now.",
  ];
}

export function payoutServer(wallet, network, policy, fetch = globalThis.fetch, now = Date.now) {
  return serveStatus(checkProviders(wallet, network, policy, fetch), policy, now);
}

// Private test entry point only. Production preflight and server never take
// a rehearsal flag from configuration or the command line.
export function rehearsalServer(wallet, network, policy, fetch = globalThis.fetch, now = Date.now) {
  return serveStatus(checkProviders(wallet, network, policy, fetch, true), policy, now);
}

function serveStatus(check, policy, now) {
  const opensAt = Date.parse(policy.opens_at);
  let checking;
  return createServer(async (req, res) => {
    res.setHeader("Access-Control-Allow-Origin", "*");
    res.setHeader("Cache-Control", "no-store");
    const bitcoin = req.url === "/bridge/status";
    if (!bitcoin && req.url !== "/lightning/status") return res.writeHead(404).end();
    if (req.method === "OPTIONS") return res.writeHead(204, { "Access-Control-Allow-Methods": "GET" }).end();
    if (req.method !== "GET") return res.writeHead(405, { Allow: "GET, OPTIONS" }).end();

    // Share concurrent reads only. A later request must see a newly paused service.
    checking ??= check().finally(() => { checking = undefined; });
    // Preflight can verify both providers before launch. The public wallet
    // gets only recovery data until the exact opening, even on the UTC date.
    const checked = await checking;
    // Mark a scheduled closure only if both live provider checks passed.
    // An outage must stay distinguishable from a healthy first start.
    const visible = now() < opensAt && checked.bridge && checked.lightning
      ? { recovery: { ...checked.recovery, opens_at: policy.opens_at } }
      : checked;
    const [code, body] = answer(visible)[bitcoin ? "bitcoin" : "lightning"];
    res.setHeader("Content-Type", "application/json");
    res.writeHead(code).end(JSON.stringify(body));
  });
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const sdk = pathToFileURL(process.cwd() + "/dist/sdk/");
  const { glue, wasm, network } = JSON.parse(await readFile(new URL("manifest.json", sdk), "utf8"));
  requireMatch(/^[a-f0-9]{16}\/glass_wallet\.js$/.test(glue)
    && wasm === glue.replace(/\.js$/, "_bg.wasm"));
  const module = await import(new URL(glue, sdk));
  await module.default({ module_or_path: await readFile(new URL(wasm, sdk)) });
  const policy = JSON.parse(await readFile("/etc/glasscoins/payouts-mainnet.json", "utf8"));
  if (process.argv[2] === "--check") {
    for (const note of await preflight(module.GlassWallet, network, policy, process.argv[3], fetch)) {
      console.error(note);
    }
  } else {
    payoutServer(module.GlassWallet, network, policy).listen(9561, launchHost);
  }
}
