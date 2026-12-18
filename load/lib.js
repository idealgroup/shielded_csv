// Shared by the load scripts: service URLs, the ramp/steady scenario plan, a
// seeded PRNG and the chain data the read services are asked about.
import http from 'k6/http';
import { fail } from 'k6';

export const U = {
  publisher: __ENV.PUBLISHER || 'http://127.0.0.1:18080',
  vrpc: __ENV.VRPC || 'http://127.0.0.1:18090',
  archive: __ENV.ARCHIVE || 'http://127.0.0.1:18100',
  courier: __ENV.COURIER || 'http://127.0.0.1:18110',
  validator: __ENV.VALIDATOR || 'http://127.0.0.1:18120',
  explorer: __ENV.EXPLORER || 'http://127.0.0.1:18130',
  web: __ENV.WEB || 'http://127.0.0.1:18300',
  faucet: __ENV.FAUCET_URL || 'http://127.0.0.1:18140',
  welcome: __ENV.WELCOME_URL || 'http://127.0.0.1:18141',
};
export const DATA = __ENV.DATA || './data';

const P95_MS = Number(__ENV.P95_MS || 500);
const P99_MS = Number(__ENV.P99_MS || 2000);
const ERR_RATE = Number(__ENV.ERR_RATE || 0.01);

// k6 options for MODE=ramp (default): one constant-VU scenario per level in
// LEVELS, each with its own thresholds, so the summary says which levels held;
// MODE=steady: a constant arrival rate of RATE iterations/s for DURATION s.
// `routes` are the request names a steady run reports separately.
export function plan(routes = [], exec = 'run', correctness = {}) {
  const mode = __ENV.MODE || 'ramp';
  const scenarios = {};
  const thresholds = { ...correctness };
  if (mode === 'steady') {
    const rate = Number(__ENV.RATE || 100);
    const max = Number(__ENV.VUS_MAX || 500);
    scenarios.steady = {
      executor: 'constant-arrival-rate',
      rate,
      timeUnit: '1s',
      duration: `${__ENV.DURATION || 30}s`,
      preAllocatedVUs: Math.min(rate, max),
      maxVUs: max,
      exec,
    };
    thresholds.http_req_failed = [`rate<${ERR_RATE}`];
    thresholds.http_req_duration = [`p(95)<${P95_MS}`, `p(99)<${P99_MS}`];
    thresholds.dropped_iterations = ['count==0'];
    for (const name of routes) thresholds[`http_req_duration{name:${name}}`] = [`p(95)<${P95_MS}`];
  } else {
    const levels = (__ENV.LEVELS || '1,4,16,64,128,256').split(',').map(Number);
    const step = Number(__ENV.STEP_SECS || 10);
    const grace = Number(__ENV.GRACE_SECS || 30);
    levels.forEach((vus, i) => {
      const name = `vus${vus}`;
      scenarios[name] = {
        executor: 'constant-vus',
        vus,
        duration: `${step}s`,
        gracefulStop: `${grace}s`,
        startTime: `${i * (step + grace + 2)}s`,
        exec,
        // Distinct sigils per level for the publisher script.
        env: { LEVEL_BASE: String(i * Number(__ENV.LEVEL_STRIDE || 15000)) },
      };
      thresholds[`http_req_failed{scenario:${name}}`] = [`rate<${ERR_RATE}`];
      thresholds[`http_req_duration{scenario:${name}}`] = [`p(95)<${P95_MS}`];
      // Include measured per-level request counts in the exported summary.
      thresholds[`http_reqs{scenario:${name}}`] = ['count>=0'];
    });
  }
  return {
    scenarios,
    thresholds,
    summaryTrendStats: ['avg', 'min', 'med', 'p(90)', 'p(95)', 'p(99)', 'max'],
  };
}

// A small seeded PRNG (mulberry32): the same seed and VU give the same picks.
export function prng(seed) {
  let a = (seed + Number(__ENV.SEED || 1) * 2654435761) >>> 0;
  return () => {
    a = (a + 0x6d2b79f5) >>> 0;
    let t = a;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

export function pick(rand, list) {
  return list[Math.floor(rand() * list.length)];
}

export function unhex(s) {
  const bytes = new Uint8Array(s.length / 2);
  for (let i = 0; i < bytes.length; i++) bytes[i] = parseInt(s.substr(2 * i, 2), 16);
  return bytes;
}

export function hex32(n) {
  return n.toString(16).padStart(64, '0');
}

export function get(url, name, params = {}, codes = [200]) {
  return http.get(url, { responseCallback: http.expectedStatuses(...codes), ...params, tags: { ...params.tags, name } });
}

// What the chain holds, from the explorer: blocks' roots, the nullifiers they
// accepted and the transactions that carried them, up to `limit` blocks, paged
// with `before` (the validator's listing can answer short pages, so each
// page asks only for what is still missing). Seed the
// node first (`k6 run load/seed.js`). With `soft`, a sample with no landed
// block returns null instead of failing, and a page that is not a list of
// block objects (each with an integer `number`) throws, so a caller can tell
// a malformed answer from an empty one; `name` and `tags` label its requests,
// and `timeout` (a k6 duration such as '10s') bounds each of them.
export function chainSample(limit, { name = 'setup', tags = {}, soft = false, timeout } = {}) {
  const blocks = [];
  let page = '';
  while (blocks.length < limit) {
    const res = get(`${U.explorer}/blocks?limit=${limit - blocks.length}${page}`, name, timeout === undefined ? { tags } : { tags, timeout });
    const got = res.status === 200 ? res.json() : [];
    if (soft && !(Array.isArray(got) && got.every((b) => b !== null && typeof b === 'object' && Number.isInteger(b.number)))) {
      throw new Error('the explorer answered a malformed block page');
    }
    if (got.length === 0) break;
    blocks.push(...got);
    const oldest = got[got.length - 1].number;
    if (oldest <= 1) break;
    page = `&before=${oldest}`;
  }
  if (blocks.length < 1) {
    if (soft) return null;
    fail('the node has no blocks: run `k6 run load/seed.js` first');
  }
  // Under validator sequencing a block lists its nullifiers itself, and has
  // no DA transactions until its batch is posted; the explorer indexes its
  // publications once the batch has landed (`l1_confirmed`). Only landed
  // blocks' nullifiers and transactions are asked about.
  const landed = blocks.filter((b) => b.state === undefined || b.state === 'l1_confirmed');
  const txs = landed.flatMap((b) => b.txs);
  const nullifiers = landed.flatMap((b) => b.nullifiers || []);
  const c = {
    roots: blocks.map((b) => b.root).reverse(), // oldest first
    txids: txs.map((t) => t.txid),
    nullifiers: nullifiers.length ? nullifiers : txs.flatMap((t) => t.nullifiers),
  };
  if (c.txids.length < 1 || c.nullifiers.length < 1) {
    if (soft) return null;
    fail('no block has landed with its publications indexed: seed the node (`k6 run load/seed.js` waits for that)');
  }
  return c;
}

// The chain as a script's setup: up to 100 blocks, failing when there is
// nothing to ask about. It takes no arguments, since the scripts that export
// it as `setup` are called by k6 with arguments of its own.
export function chain() {
  return chainSample(100);
}
