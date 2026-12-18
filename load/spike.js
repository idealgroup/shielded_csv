// The launch spike: new wallets arriving at each of LEVELS per second (default
// 25,50,100,200,400) for STEP_SECS (20) each, against the node, the faucet
// and the web app's server (load/profile.sh with FAUCET=1 WEB=1), every level
// with thresholds of its own, so the summary shows the highest that holds.
//
// One iteration of `wallets` is one new wallet, as the browser makes one
// (the request-mix note in load/README.md, Launch spike):
//   - GET / and what index.html preloads (the module chunks, the wallet's
//     wasm, fonts, icons, manifest.json), Accept-Encoding br and gzip, as a
//     first visit with an empty cache;
//   - on creation: the vRPC's non-inclusion of a fresh nullifier, the
//     faucet's /status on mount, the server's GET /welcome-retry;
//   - POST /create of a request of its own (faucet_data's), from a client
//     address of its own (X-Forwarded-For, each wallet in a /24 of its own,
//     which TRUST_PROXY=loopback reads as Caddy's), as the browser's
//     captcha.js does it: a `challenge` answer is solved (load/solver.mjs,
//     since k6 cannot run Argon2id), the device's solving time waited
//     (SOLVE_SECS), and the solution sent back, up to 3 rounds; the
//     server's `429` `{ error: "busy", retry_after }` is waited out and
//     asked again, up to BUSY_TRIES (10). The outcome is counted: welcome
//     queued free, queued once solved, or refused for capacity: gave up
//     busy, still challenged after 3 rounds, each at a higher level than
//     the last solved (unsolved), or `welcome: false` `full` (the faucet's
//     queue); anything else is an operational failure, create_failed by
//     error (`welcome: false` `unavailable` or another error, an unexpected
//     status or any other 429, a lost connection, an answer from the server
//     or the solver that is not the JSON expected, a challenge the solver
//     could not solve, a solution the server rejected);
//   - one backup upload, a 4 KiB first upload from load_data's fill.json,
//     while they last (then counted as skipped); it must be stored (`204`):
//     a `507` (the backup cap full) is counted apart, as backups_full, and
//     fails the check, since a new wallet's first backup must be kept.
// k6 fetches as a browser over HTTP/1.1, six at once per host.
//
// Beside them, at each level, the population of open tabs that many
// arrivals make: LEVEL × SESSION_SECS (60) tabs, or TABS, each sending one
// signed POST /list a second to the courier under validator sequencing
// (load_data's bodies, four mailboxes each), at most POLL_MAX a second. A new
// wallet's cycle also asks the vRPC about its pending welcome coin about
// twice a second until it lands; that is approximated as LEVEL × PENDING_SECS
// (5) × 2 reads a second of inclusion, consistency and range proofs, since
// k6 cannot hold a per-wallet timeline across iterations cheaply. POST /tx at
// TX_RATE (20) a second (load_data's sigils, TX_RATE × STEP_SECS + 1 a
// level from FIRST_SIGIL), and the canary: every service's /health (the web
// server's GET /welcome-retry) 20 times a second. With PROOFS=1, a stand-in
// coin proof of PROOF_BYTES (200 KiB) for each new wallet, at most
// PROOF_RATE (50, what the faucet pays) a second: posted to a mailbox, then
// fetched and deleted by its recipient, signed. Real proof sizes are not
// known while PCD proofs are stubs; this stands in for them.
//
// With SPIKE_FIXTURES (load/profile.sh spike sets it), the list bodies, the
// transactions and the proof reads' signatures come fresh from the
// `load_data --serve-spike` helper instead: each polling VU holds one list
// body of its own, and each POST /tx signs a sigil of its own at the
// current vRPC anchor. Each fixture request (the helper's inputs and
// receipt verdicts, the explorer refresh) is bounded by FIXTURE_TIMEOUT_SECS
// (10), which should stay below GRACE_SECS, so that a stalled one fails as a
// timed-out request rather than being cut off by gracefulStop.
//
// Thresholds per level: the canary's p99 under CANARY_P99_MS (250), each
// route's p95 under P95_MS (500; the wasm P95_WASM_MS, 2000; /create
// P95_CREATE_MS, 2500, the server's own queue of challenges), failed requests
// under ERR_RATE (1%) with each route's expected statuses, every check
// passed, no operational /create failure (create_failed), no full backup,
// no data exhausted, with SPIKE_FIXTURES no transaction left unsettled
// (receipts_unverified: counted from before its POST /tx until it is refused
// or its receipt verified, so an iteration cut off by gracefulStop anywhere
// between leaves it at 1) and no fixture request left outstanding
// (fixtures_outstanding, likewise, for one cut off mid-request), and no
// dropped canary iterations (the canary is cheap and has VUs to spare, so drops
// there mean k6 itself, or every service, could not keep up). Dropped
// iterations elsewhere are reported, not failed. The faucet pays welcomes at
// about 50 a second, so its backlog passes 100 and the server's surge makes
// /create answer level-5 challenges: expected launch behaviour. The server
// makes challenges on two threads, so it mints at most about 74 a second
// (27 ms an Argon2id key; about 115 on an M4) and answers `busy` past that.
import http from 'k6/http';
import exec from 'k6/execution';
import { check, sleep } from 'k6';
import { Counter, Gauge, Trend } from 'k6/metrics';
import { SharedArray } from 'k6/data';
import { U, DATA, prng, pick, unhex, get, chain, chainSample, hex32 } from './lib.js';
import { run as submit, postTransaction, diagnostics, sigils, first as FIRST_SIGIL } from './publisher.js';

const levels = (__ENV.LEVELS || '25,50,100,200,400').split(',').map(Number);
const STEP = Number(__ENV.STEP_SECS || 20);
// Long enough for a wallet started at a level's end to solve and be admitted.
const GRACE = Number(__ENV.GRACE_SECS || 30);
const SESSION_SECS = Number(__ENV.SESSION_SECS || 60);
const POLL_MAX = Number(__ENV.POLL_MAX || Infinity);
const TABS = __ENV.TABS ? Number(__ENV.TABS) : null;
const BUSY_TRIES = Number(__ENV.BUSY_TRIES || 10);
// The device's time to solve a challenge of `level`: SOLVE_SECS if set,
// else the server's estimate for one desktop core, 0.6 s at level 1,
// doubling a level (web/server.js). A browser solving on four workers
// takes about a quarter of that; a phone longer.
const solveSecs = (level) => (__ENV.SOLVE_SECS ? Number(__ENV.SOLVE_SECS) : 0.6 * 2 ** (Math.max(level, 1) - 1));
const PROOFS = Boolean(__ENV.PROOFS);
const PROOF_BYTES = Number(__ENV.PROOF_BYTES || 200 * 1024);
const PROOF_RATE = Number(__ENV.PROOF_RATE || 50);
// POST /create, apart from WEB in a Caddy run: through Caddy
// every wallet would share k6's address (profile.sh, CADDY=1).
const CREATE = __ENV.CREATE_URL || U.web;
const SOLVER = __ENV.SOLVER || 'http://127.0.0.1:18310';
const PENDING_SECS = Number(__ENV.PENDING_SECS || 5);
const TX_RATE = Number(__ENV.TX_RATE || 20);
const P95_MS = Number(__ENV.P95_MS || 500);
const P95_WASM_MS = Number(__ENV.P95_WASM_MS || 2000);
// A challenge costs the server an Argon2id derivation, two made at a time;
// past 150 queued (about 2 s of work) it answers busy instead. So /create
// waits up to about that long by design: more means the bound failed.
const P95_CREATE_MS = Number(__ENV.P95_CREATE_MS || 2500);
const CANARY_P99_MS = Number(__ENV.CANARY_P99_MS || 250);
const ERR_RATE = Number(__ENV.ERR_RATE || 0.01);
// The bound on each fixture request; keep it below GRACE_SECS.
const FIXTURE_TIMEOUT = `${Number(__ENV.FIXTURE_TIMEOUT_SECS || 10)}s`;

const welcomes = new SharedArray('welcomes', () => JSON.parse(open(`${__ENV.FAUCET_DATA || DATA}/welcomes.json`)));
// The 4 KiB first uploads (every fourth fill key), with their read signatures' order kept.
const backups = new SharedArray('backups', () => JSON.parse(open(`${DATA}/fill.json`)).filter((row) => row[2] === 4096));
const fixtures = __ENV.SPIKE_FIXTURES;
const lists = fixtures ? [] : new SharedArray('lists', () => JSON.parse(open(`${DATA}/signed.json`)).lists);
// Only a 4 KiB backup's worth per VU: thousands of VUs each hold a copy.
const content = new Uint8Array(open(`${DATA}/content.bin`, 'b')).slice(0, 4096);
const rand = prng(__VU);

const proofRows = PROOFS ? new SharedArray('proofs', () => JSON.parse(open(`${DATA}/signed.json`)).proofs) : [];
const boxes = PROOFS ? new SharedArray('boxes', () => JSON.parse(open(`${DATA}/signed.json`)).mailboxes.map((row) => row.slice(0, 2))) : [];

const accepted = new Counter('welcomes_accepted');
const solvedQueued = new Counter('welcomes_solved');
const challenged = new Counter('create_challenge');
const challengeMs = new Trend('create_challenge_ms', true);
const solverMs = new Trend('solver_ms', true);
const admitMs = new Trend('create_admit_s', false);
const busy = new Counter('create_busy');
const gaveUp = new Counter('create_gave_up');
const unsolved = new Counter('create_unsolved');
const refused = new Counter('create_refused');
const failed = new Counter('create_failed');
const proofsDone = new Counter('proofs_delivered');
const proofsFull = new Counter('proofs_full');
const skipped = new Counter('backups_skipped');
const backupsFull = new Counter('backups_full');
const backupsLimited = new Counter('backups_rate_limited');
const exhausted = new Counter('data_exhausted');
// With fixtures: transactions submitted whose outcome is not settled, 1 from
// before POST /tx until it is refused (non-200) or its receipt verified.
const unverified = new Counter('receipts_unverified');
// With fixtures: fixture requests sent less those that returned, so one cut
// off by gracefulStop is left counted.
const outstanding = new Counter('fixtures_outstanding');
// The level's length, recorded for table.sh's rates.
const stepSecs = new Gauge('step_secs');

const services = ['publisher', 'vrpc', 'archive', 'validator', 'explorer', 'courier', 'faucet', 'web'];
const routes = [
  'web index', 'web js', 'web wasm', 'web font', 'web icon', 'web manifest',
  'vrpc non-inclusion', 'faucet status', 'web welcome-retry', 'web create', 'courier PUT backup',
  'courier POST list', 'vrpc inclusion', 'vrpc consistency', 'vrpc range', 'publisher POST /tx',
  ...(PROOFS ? ['courier POST proof', 'courier GET proof', 'courier DELETE proof'] : []),
];

// One scenario per kind per level, the levels one after another; requests
// carry their level as a tag, which the thresholds select on.
const scenarios = {};
const thresholds = {};
let base = 0;
let proofBase = 0;
// Each level's POST /tx take sigils of their own: the level's arrivals, and
// the one more a constant arrival rate may start at its end.
const TX_STRIDE = Math.ceil(TX_RATE * STEP) + 1;
levels.forEach((level, i) => {
  const startTime = `${i * (STEP + GRACE + 2)}s`;
  const common = { executor: 'constant-arrival-rate', timeUnit: '1s', duration: `${STEP}s`, startTime, gracefulStop: `${GRACE}s`, tags: { level: String(level), target: 'service' } };
  // VUs made mid-run take k6 a while (each runs the init code), so a
  // scenario starts with those it expects to need at once, `ready`. VU
  // counts derived from rates and times are rounded up: k6 takes integers.
  const rate = (name, r, fn, vus, env = {}, ready = Math.min(Math.round(r), 50)) => {
    if (r <= 0) return;
    const maxVUs = Math.ceil(vus);
    scenarios[`${name}${level}`] = { ...common, rate: Math.round(r), preAllocatedVUs: Math.min(Math.ceil(ready), maxVUs), maxVUs, exec: fn, env };
    // Dropped iterations carry the scenario's name, not its tags.
    thresholds[`dropped_iterations{scenario:${name}${level}}`] = [name === 'canary' ? 'count==0' : 'count>=0'];
  };
  // Each wallet takes rows of its own: the levels' rows follow one another.
  // A wallet that solves waits seconds: VUs for that many at once.
  rate('wallets', level, 'wallet', Number(__ENV.WALLET_VUS || Math.min(level * (solveSecs(5) + 15), 8000)), { ROW_BASE: String(base) },
    Math.ceil(level * (solveSecs(5) + 3)));
  if (PROOFS) rate('proofs', Math.min(level, PROOF_RATE), 'proof', 2000, { ROW_BASE: String(proofBase) });
  base += level * STEP + 1;
  proofBase += Math.min(level, PROOF_RATE) * STEP + 1;
  rate('poll', Math.min(TABS ?? level * SESSION_SECS, POLL_MAX), 'poll', 4000, {}, 200);
  rate('pending', level * PENDING_SECS * 2, 'pending', 2000);
  rate('tx', TX_RATE, 'tx', 200, { LEVEL_BASE: String(i * TX_STRIDE) });
  rate('canary', 20, 'canary', 100);
  const t = (metric, cond) => { thresholds[`${metric}{level:${level}}`] = cond; };
  for (const s of services) thresholds[`http_req_duration{level:${level},name:health ${s}}`] = [`p(99)<${CANARY_P99_MS}`];
  for (const r of routes) thresholds[`http_req_duration{level:${level},name:${r}}`] = [`p(95)<${r === 'web wasm' ? P95_WASM_MS : r === 'web create' ? P95_CREATE_MS : P95_MS}`];
  thresholds[`http_req_failed{level:${level}}`] = [`rate<${ERR_RATE}`];
  // Separate shared-address throttling from service failures. These
  // counters are diagnostic only. Every existing threshold still applies.
  for (const route of ['courier POST list', 'courier PUT backup', 'vrpc consistency', 'vrpc range', 'publisher POST /tx']) {
    thresholds[`http_reqs{level:${level},name:${route},status:429}`] = ['count>=0'];
  }
  // Correctness, per level: every check passed, no operational /create
  // failure, no new wallet's backup refused full, and no level out of data;
  // with fixtures, no transaction left unsettled and no fixture request
  // left outstanding.
  if (fixtures) {
    thresholds[`http_req_failed{level:${level},target:service}`] = [`rate<${ERR_RATE}`];
    thresholds[`http_req_failed{level:${level},target:fixture}`] = ['rate==0'];
    t('receipts_unverified', ['count==0']);
    t('fixtures_outstanding', ['count==0']);
  }
  t('checks', ['rate==1']);
  for (const m of ['create_failed', 'backups_full', 'data_exhausted']) t(m, ['count==0']);
  // Exported for the table, with no bound.
  for (const m of ['welcomes_accepted', 'welcomes_solved', 'create_challenge', 'create_busy', 'create_gave_up', 'create_unsolved',
    'create_refused', 'backups_skipped', 'proofs_delivered', 'proofs_full']) t(m, ['count>=0']);
  for (const m of ['create_challenge_ms', 'solver_ms', 'create_admit_s']) t(m, ['max>=0']);
  thresholds[`iterations{scenario:wallets${level}}`] = ['count>=0'];
  thresholds[`data_received{scenario:wallets${level}}`] = ['count>=0'];
  thresholds[`data_received{level:${level}}`] = ['count>=0'];
});

// A plan past the data stops before it starts: each wallet and stand-in
// proof takes a row of its own, each POST /tx a sigil of its own.
const short = [
  [welcomes.length, base, 'welcome requests', 'FAUCET_WELCOMES'],
  [proofRows.length, PROOFS ? proofBase : 0, 'stand-in proofs', 'SPIKE_PROOFS'],
  [sigils.length, !fixtures && TX_RATE > 0 ? FIRST_SIGIL + levels.length * TX_STRIDE : 0, 'sigils', 'LOAD_SIGILS'],
].filter(([have, want]) => have < want);
if (short.length) {
  throw new Error(`the plan needs more data than it has: ${short.map(([have, want, what, knob]) => `${want} ${what}, not ${have} (${knob})`).join('; ')}`);
}

export const options = {
  scenarios,
  thresholds,
  summaryTrendStats: ['avg', 'min', 'med', 'p(90)', 'p(95)', 'p(99)', 'max'],
  setupTimeout: '120s',
};

// The files index.html preloads, by kind, and the chain the vRPC reads ask about.
export function setup() {
  const index = http.get(`${U.web}/`, { tags: { name: 'setup' } }).body;
  const assets = [];
  for (const [, tag] of index.matchAll(/<link ([^>]*)>/g)) {
    const href = (tag.match(/href="(\/[^"]*)"/) || [])[1];
    const rel = (tag.match(/rel="([^"]*)"/) || [])[1];
    if (!href || !['modulepreload', 'preload', 'manifest', 'shortcut icon', 'apple-touch-icon'].includes(rel)) continue;
    const name = href.endsWith('.wasm') ? 'web wasm' : href.endsWith('.js') ? 'web js' : href.endsWith('.woff2') ? 'web font'
      : href.endsWith('.json') ? 'web manifest' : 'web icon';
    assets.push([href, name]);
  }
  if (!assets.some(([, name]) => name === 'web wasm')) throw new Error('index.html preloads no wasm: is WEB_DIST a built app?');
  stepSecs.add(STEP);
  return { assets, chain: chain() };
}

// A distinct, public-looking client address for wallet n, each in a /24 of
// its own (the server's free tier is one wallet an address, eight a /24).
const FIRST = [23, 31, 37, 45, 52, 62, 77, 81, 89, 95, 101, 109, 118, 125, 151, 176, 185, 193, 203, 212];
const address = (n) => `${FIRST[(n >> 16) % FIRST.length]}.${(n >> 8) & 255}.${n & 255}.${10 + (n % 240)}`;
const browser = { 'Accept-Encoding': 'br, gzip' };
const json = { 'Content-Type': 'application/json' };

export function wallet(data) {
  const n = Number(__ENV.ROW_BASE) + exec.scenario.iterationInTest;
  if (exec.scenario.iterationInTest === 0) console.log(`phase-start ${exec.scenario.name} ${exec.scenario.startTime}`);
  // Bodies are dropped undecoded (responseType none): the bytes a wallet
  // takes are what crossed the wire, data_received of its scenario.
  get(`${U.web}/`, 'web index', { headers: browser, responseType: 'none' });
  http.batch(data.assets.map(([href, name]) => ['GET', `${U.web}${href}`, null, { headers: browser, tags: { name }, responseType: 'none' }]));
  get(`${U.vrpc}/non-inclusion/${hex32(Math.floor(rand() * 2 ** 48) + 2 ** 49)}`, 'vrpc non-inclusion');
  get(`${U.faucet}/status`, 'faucet status');
  get(`${U.web}/welcome-retry`, 'web welcome-retry');

  const request = welcomes[n];
  if (request === undefined) {
    exhausted.add(1);
    return;
  }
  admit(request, address(n), n);

  const backup = backups[n];
  if (backup === undefined) {
    skipped.add(1);
    return;
  }
  const [key, signature, length] = backup;
  const body = new Uint8Array(96 + length);
  body.set(unhex(signature), 32); // the previous backup's digest: zero, a first upload
  body.set(content.subarray(0, length), 96);
  // A 507 is the courier's own bound, not a failed request, but the
  // wallet's backup was not kept: counted apart, and the check fails.
  const put = http.put(`${U.courier}/backup/${key}`, body.buffer, {
    tags: { name: 'courier PUT backup' },
    responseCallback: http.expectedStatuses(204, 507),
  });
  if (put.status === 507) backupsFull.add(1);
  if (put.status === 429) backupsLimited.add(1);
  check(put, { 'backup stored': (r) => r.status === 204 });
}

// A response's body as a JSON object, or null: no body, not JSON, or JSON
// that is not an object.
function object(res) {
  try {
    const value = res.json();
    return value !== null && typeof value === 'object' && !Array.isArray(value) ? value : null;
  } catch (e) {
    return null;
  }
}

// The seconds a `busy` answer says to wait, or 0 for any other response. The
// server's only 429 on /create is its structured busy (create-handler.js
// `busy`: `{ error: "busy", retry_after }`, a whole number of seconds), for
// its challenge queue (`overloaded`) or the client's challenge limiter. Any
// other 429 (a `rate_limited`, a proxy's limit) is not capacity the server
// meant to report, and is an operational failure.
function busyWait(res) {
  if (res.status !== 429) return 0;
  const answer = object(res);
  return answer && answer.error === 'busy' && Number.isInteger(answer.retry_after) && answer.retry_after > 0 ? answer.retry_after : 0;
}

// One POST /create, waiting out `busy` as the browser does (get-coins.js):
// the response, or null once it gave up.
function create(body, from) {
  for (let tries = 0; ; tries++) {
    const res = http.post(`${CREATE}/create`, JSON.stringify(body), {
      headers: { ...json, 'X-Forwarded-For': from },
      tags: { name: 'web create' },
      responseCallback: http.expectedStatuses(200, 429),
    });
    const wait = busyWait(res);
    if (!wait) return res;
    busy.add(1);
    if (tries >= BUSY_TRIES) return null;
    sleep(Math.min(60, wait));
  }
}

// The level a challenge answer asks, or null when the answer is not one the
// solver and the device's wait can use (an object, its level an integer).
function challengeLevel(challenge) {
  const level = challenge && challenge.parameters && challenge.parameters.data && challenge.parameters.data.level;
  return challenge !== null && typeof challenge === 'object' && Number.isInteger(level) ? level : null;
}

// Whether `solution` has the shape the server verifies (altcha-lib's
// verifySolution, web/server.js `verifiedSolution`): a `counter`, an integer
// from 0 to 2^32 − 1 (its uint32 counter mode), and a `derivedKey` of
// `keyLength` (32) bytes in lowercase hex that starts with the challenge's
// `keyPrefix`, as solveChallenge returns it. Anything less the server would
// answer with another challenge, which would read as capacity.
function wellFormed(solution, challenge) {
  if (solution === null || typeof solution !== 'object') return false;
  const { counter, derivedKey } = solution;
  const { keyLength = 32, keyPrefix } = challenge.parameters;
  return Number.isInteger(counter) && counter >= 0 && counter <= 0xffffffff
    && typeof derivedKey === 'string' && /^(?:[0-9a-f]{2})+$/.test(derivedKey) && derivedKey.length === 2 * keyLength
    && typeof keyPrefix === 'string' && derivedKey.startsWith(keyPrefix.toLowerCase());
}

// A new wallet's admission (captcha.js `admitted`): ask, then solve each
// challenge, wait what the device would, and answer, up to three rounds.
// Refusals for capacity are counted apart (gave up busy, unsolved, refused
// `full`); every other outcome but a welcome is an operational failure,
// create_failed by error: `http <status>` (with the server's error, as
// `http 429 rate_limited`), `create malformed` (a /create answer that is
// not a JSON object of the expected shape), `solver http <status>`,
// `solver malformed` (no JSON object with a `solution` whose `counter` and
// `derivedKey` are well formed), `solution rejected`, or `exception` for
// anything that throws.
// The challenge sent back is the server's own, as it was asked: only the
// solution is the solver's. A solved challenge answered with another is
// capacity only when the new one asks a higher level: the server asks the
// level now required, and answers a solution of a lower level with a new
// challenge unchecked (create-handler.js). One at the solved level or lower
// means the solution itself failed verification (it is checked whenever
// its level suffices, and every challenge lives at least ten minutes, far
// past a wallet's solving and waiting), counted `solution rejected`. The
// one exception is compound: a solution verified (its nonce spent) as the
// level rose, then told busy, and resent after the level fell again.
// Row n's acceptance is logged (profile.sh, --console-output), so that the
// drain can check its recipient's delivery.
function admit(request, from, n) {
  try {
    admission(request, from, n);
  } catch (e) {
    failed.add(1, { error: 'exception' });
    console.warn(`admit ${n}: ${e}`);
  }
}

function admission(request, from, n) {
  const started = Date.now();
  let res = create({ request }, from);
  let answer = res && res.status === 200 ? object(res) : null;
  let rounds = 0;
  let solvedLevel = null;
  for (; answer && answer.challenge !== undefined && rounds < 3; rounds++) {
    const challenge = answer.challenge;
    const level = challengeLevel(challenge);
    if (level === null) return failed.add(1, { error: 'create malformed' });
    if (solvedLevel !== null && level <= solvedLevel) return failed.add(1, { error: 'solution rejected' });
    challenged.add(1);
    challengeMs.add(res.timings.duration);
    const solving = Date.now();
    const solved = http.post(`${SOLVER}/solve`, JSON.stringify(challenge), { tags: { name: 'solver' }, timeout: '120s' });
    if (solved.status !== 200) return failed.add(1, { error: `solver http ${solved.status}` });
    const answered = object(solved);
    if (!answered || !wellFormed(answered.solution, challenge)) return failed.add(1, { error: 'solver malformed' });
    solverMs.add(solved.timings.duration);
    sleep(Math.max(0, solveSecs(level) - (Date.now() - solving) / 1000));
    solvedLevel = level;
    res = create({ challenge, solution: answered.solution, request }, from);
    answer = res && res.status === 200 ? object(res) : null;
  }
  if (!res) return gaveUp.add(1);
  if (res.status !== 200) {
    const error = (object(res) || {}).error;
    return failed.add(1, { error: `http ${res.status}${typeof error === 'string' && /^[a-z_]{1,32}$/.test(error) ? ` ${error}` : ''}` });
  }
  if (!answer) return failed.add(1, { error: 'create malformed' });
  if (answer.challenge !== undefined) {
    const level = challengeLevel(answer.challenge);
    if (level === null) return failed.add(1, { error: 'create malformed' });
    return solvedLevel !== null && level <= solvedLevel ? failed.add(1, { error: 'solution rejected' }) : unsolved.add(1);
  }
  if (typeof answer.welcome !== 'boolean') return failed.add(1, { error: 'create malformed' });
  if (!answer.welcome && answer.error === 'full') return refused.add(1, { error: 'full' });
  if (!answer.welcome) return failed.add(1, { error: String(answer.error) });
  accepted.add(1);
  console.log(`welcome-accepted ${n} accepted_ms=${Date.now()} start_ms=${exec.scenario.startTime} level=${exec.scenario.name}`);
  if (rounds) solvedQueued.add(1);
  admitMs.add((Date.now() - started) / 1000);
}

// A stand-in coin proof, delivered and then picked up: posted behind its
// mailbox's opening, fetched and deleted with load_data's signatures. The
// body is load_data's, 0..255 repeated with the proof's number over the
// first 8 bytes, built once per VU and renumbered.
let proofBody = null;
export function proof() {
  const p = Number(__ENV.ROW_BASE) + exec.scenario.iterationInTest;
  const row = proofRows[p];
  if (row === undefined) return exhausted.add(1);
  const [n, id] = row;
  const [fetch, remove] = fixtures ? fixture(`/proof/${p}`, (v) => Array.isArray(v) && v.length === 2 && v.every((a) => typeof a === 'string' && a.length > 0)) : row.slice(2);
  const [mailbox, opening] = boxes[n];
  if (!proofBody) {
    proofBody = new Uint8Array(64 + PROOF_BYTES);
    for (let i = 0; i < PROOF_BYTES; i++) proofBody[64 + i] = i & 255;
  }
  proofBody.set(unhex(opening), 0);
  const view = new DataView(proofBody.buffer, 64, 8);
  view.setUint32(0, p % 2 ** 32, true);
  view.setUint32(4, Math.floor(p / 2 ** 32), true);
  const res = http.post(`${U.courier}/${mailbox}`, proofBody.buffer, {
    tags: { name: 'courier POST proof' },
    responseCallback: http.expectedStatuses(201, 507),
  });
  if (res.status === 507) return proofsFull.add(1);
  check(res, { 'proof id as signed': (r) => r.json('id') === id });
  const got = get(`${U.courier}/${mailbox}/${id}`, 'courier GET proof', { headers: { Authorization: fetch }, responseType: 'none' });
  http.del(`${U.courier}/${mailbox}/${id}`, null, {
    headers: { Authorization: remove },
    tags: { name: 'courier DELETE proof' },
    responseCallback: http.expectedStatuses(204),
  });
  if (got.status === 200) proofsDone.add(1);
}

// The helper only supplies test inputs. Every scenario tags its requests
// `target:service`; these override that with `target:fixture`, so successful
// fixture requests cannot dilute the measured service error rate. The scenario
// carries the tag, not options.tags, which a `--tag` on the command line
// replaces. The body is parsed and checked against `valid` inside the check,
// so a malformed input fails a check before the iteration stops. The request
// is counted outstanding until it returns (no finally: one cut off by
// gracefulStop stays counted) and bounded by FIXTURE_TIMEOUT, so a stall
// fails as status 0.
function fixture(path, valid) {
  outstanding.add(1);
  const res = http.get(`${fixtures}${path}`, { tags: { name: 'fixture input', target: 'fixture' }, timeout: FIXTURE_TIMEOUT });
  outstanding.add(-1);
  let value;
  const ok = check(res, {
    'fixture available': (r) => r.status === 200,
    'fixture well-formed': (r) => {
      if (r.status !== 200) return false;
      try {
        value = r.json();
      } catch (_) {
        return false;
      }
      return valid(value);
    },
  });
  if (!ok) throw new Error(`fixture ${path} returned ${res.status} or a malformed body`);
  return value;
}
const isHex = (v) => typeof v === 'string' && v.length > 0 && v.length % 2 === 0 && /^[0-9a-fA-F]+$/.test(v);

// With fixtures, each VU holds one list body (VUs spread over the
// mailboxes), refreshed every two minutes: the helper re-signs bodies older
// than a minute, so a body is at most three minutes old when sent, inside
// the courier's five-minute window.
let liveList;
let refreshListAt = 0;
export function poll() {
  if (fixtures && Date.now() >= refreshListAt) {
    liveList = unhex(fixture(`/lists/${__VU}`, isHex));
    refreshListAt = Date.now() + 120000;
  }
  const body = fixtures ? liveList : unhex(lists[exec.scenario.iterationInTest % lists.length]);
  http.post(`${U.courier}/list`, body.buffer, {
    tags: { name: 'courier POST list' },
  });
}

// A pending coin's proofs, as the cycle asks them while it waits to land.
// With fixtures, the sample is refreshed from the explorer every 30 s, the
// next refresh scheduled before this one is tried. A recent window with
// nothing landed (or an explorer error status, which the fixture error
// threshold fails) keeps the last good sample, setup's at first. A refresh
// that throws or yields a sample that is not well formed (roots and
// nullifiers non-empty lists of non-empty strings) fails the check
// `pending chain sample well-formed` and also keeps the last good sample,
// so the iteration's vRPC reads still run. A sample past the node's
// retention then fails the vRPC reads visibly, through the error thresholds.
// The refresh is bounded by FIXTURE_TIMEOUT and counted outstanding until
// it returns, as fixture() is.
let recentChain;
let refreshChainAt = 0;
const strings = (v) => Array.isArray(v) && v.length > 0 && v.every((s) => typeof s === 'string' && s.length > 0);
const wellFormedSample = (c) => c !== null && typeof c === 'object' && strings(c.roots) && strings(c.nullifiers);
// The refreshed sample, or `previous` when the refresh yields none.
function refreshedChain(previous) {
  let sample;
  outstanding.add(1);
  try {
    sample = chainSample(16, { name: 'fixture chain sample', tags: { target: 'fixture' }, soft: true, timeout: FIXTURE_TIMEOUT });
  } catch (e) {
    sample = undefined;
  }
  outstanding.add(-1);
  if (sample === null) return previous;
  const ok = sample !== undefined && wellFormedSample(sample);
  check(null, { 'pending chain sample well-formed': () => ok });
  return ok ? sample : previous;
}
export function pending(data) {
  if (fixtures && Date.now() >= refreshChainAt) {
    refreshChainAt = Date.now() + 30000;
    recentChain = refreshedChain(recentChain);
  }
  const c = (fixtures && recentChain) || data.chain;
  const r = rand();
  const fresh = hex32(Math.floor(rand() * 2 ** 48) + 2 ** 49);
  if (r < 0.4) get(`${U.vrpc}/inclusion/${pick(rand, c.nullifiers)}`, 'vrpc inclusion');
  else if (r < 0.7) get(`${U.vrpc}/consistency-roots/${c.roots[0]}/${c.roots[c.roots.length - 1]}`, 'vrpc consistency');
  else get(`${U.vrpc}/non-inclusion-range/${fresh}/${pick(rand, c.roots)}`, 'vrpc range');
}

export function tx() {
  if (!fixtures) return submit();
  const n = FIRST_SIGIL + Number(__ENV.LEVEL_BASE) + exec.scenario.iterationInTest;
  const { transaction, anchor } = fixture(`/tx/${n}`, (v) => v !== null && typeof v === 'object' && isHex(v.transaction) && v.anchor !== null && typeof v.anchor === 'object');
  // Unsettled from before the POST until the node refuses it (a non-200,
  // which postTransaction's check has already failed) or the helper's
  // verdict passes: an iteration interrupted by gracefulStop anywhere
  // between, after the node may have accepted it, records no check but
  // leaves this at 1. The publisher's every-tenth /status and /health come
  // after the outcome, so they cannot delay it.
  unverified.add(1);
  const res = postTransaction(n, transaction, true);
  if (res.status !== 200) {
    unverified.add(-1);
    diagnostics(n);
    return;
  }
  const receipt = Array.from(new Uint8Array(res.body), b => b.toString(16).padStart(2, '0')).join('');
  outstanding.add(1);
  const verdict = http.post(`${fixtures}/receipt/${n}`, JSON.stringify({ anchor, receipt }), {
    headers: json, tags: { name: 'fixture receipt verification', target: 'fixture' }, timeout: FIXTURE_TIMEOUT,
  });
  outstanding.add(-1);
  if (check(verdict, { 'publisher receipt verifies for the submitted transaction': r => r.status === 204 })) unverified.add(-1);
  diagnostics(n);
}

export function canary() {
  for (const s of services) get(s === 'web' ? `${U.web}/welcome-retry` : `${U[s]}/health`, `health ${s}`);
}
