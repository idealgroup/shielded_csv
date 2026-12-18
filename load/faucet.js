// Faucet: what the web app asks of `shielded_csv faucet`, against a real one
// beside the node (load/profile.sh with FAUCET=1). An iteration is a new
// wallet: GET /status on its mount, then its welcome, which the app's server
// forwards to the faucet's welcome listener (POST /welcome with a request of
// its own, then the read-only POST /welcome-status). One wallet in
// SIGNIN_EVERY (default 10; 0 for none) also signs in to the campaign:
// /login/github, the mock provider's /authorize as a fresh user, the
// faucet's /callback with its cookie (where the faucet calls the provider's
// token and user URLs), then POST /tokens. Apart, at REDEEM_RATE a minute
// (default 30; 0 for none), accounts faucet_data signed in spend their first
// token on POST /redeem, which pays them one by one.
//
// A welcome `503` `full` (1,000 queued) or `empty` is the faucet's own bound,
// counted apart like publisher.js's backlogged. A redeem must be paid
// (`redeems_ok`), except a `503` `busy`, the faucet's bound on a claim
// waiting for the last payout, also counted apart. The welcome requests,
// sign-ins' token requests and redeemable tokens come from the faucet_data
// example in FAUCET_DATA; each is used once. A run planned past them does not
// start: a ramp takes LEVEL_STRIDE (15,000) welcomes a level, a steady run
// RATE × DURATION and the one more a constant arrival rate may start at its
// end (the sign-in that row may take, and one more redeem, likewise). A
// level that takes more than its stride counts `data_exhausted` (raise
// FAUCET_WELCOMES and LEVEL_STRIDE).
// How fast the faucet pays the welcomes it took, and that each reached its
// recipient, is checked after the run by profile.sh, from the rows logged
// accepted and paid (--console-output).
import http from 'k6/http';
import exec from 'k6/execution';
import { check } from 'k6';
import { Counter, Rate } from 'k6/metrics';
import { SharedArray } from 'k6/data';
import { U, DATA, plan, get } from './lib.js';

const dir = __ENV.FAUCET_DATA || DATA;
const welcomes = new SharedArray('welcomes', () => JSON.parse(open(`${dir}/welcomes.json`)));
const signins = new SharedArray('signins', () => JSON.parse(open(`${dir}/signins.json`)));
const redeems = new SharedArray('redeems', () => JSON.parse(open(`${dir}/redeems.json`)));
const SIGNIN_EVERY = Number(__ENV.SIGNIN_EVERY || 10);
const REDEEM_RATE = Number(__ENV.REDEEM_RATE || 30);
// The proof-of-work level the app's server says it asked; 0 on its free path.
const LEVEL = Number(__ENV.LEVEL || 0);
// k6 users the mock provider signs in; faucet_data's start at 1,000,000.
const FIRST_USER = 2000000;

const accepted = new Counter('welcomes_accepted');
const full = new Counter('welcomes_full');
const empty = new Counter('welcomes_empty');
const signedIn = new Counter('signins_completed');
const paid = new Counter('redeems_paid');
const unpaid = new Counter('redeems_unpaid');
const busy = new Counter('redeems_busy');
const redeemedOk = new Rate('redeems_ok');
const exhausted = new Counter('data_exhausted');

const json = { 'Content-Type': 'application/json' };
const routes = ['status', 'welcome', 'welcome-status', 'login', 'authorize', 'callback', 'tokens'];
export const options = plan(routes, 'wallet', { checks: ['rate==1'], data_exhausted: ['count==0'] });

// The rows the plan takes, checked against the data before anything runs.
const steady = (__ENV.MODE || 'ramp') === 'steady';
const levels = (__ENV.LEVELS || '1,4,16,64,128,256').split(',').length;
const STRIDE = Number(__ENV.LEVEL_STRIDE || 15000);
// The last welcome row a wallet may take: a ramp's levels stop at their
// stride; a constant arrival rate may start one more at its end than
// rate × duration, as may the redeems'.
const last = steady ? Math.ceil(Number(__ENV.RATE || 100) * Number(__ENV.DURATION || 30)) : levels * STRIDE - 1;
const span = steady ? Number(__ENV.DURATION || 30) : levels * (Number(__ENV.STEP_SECS || 10) + Number(__ENV.GRACE_SECS || 30) + 2);
const short = [
  [welcomes.length, last + 1, 'welcomes', 'FAUCET_WELCOMES'],
  [signins.length, SIGNIN_EVERY > 0 ? Math.floor(last / SIGNIN_EVERY) + 1 : 0, 'sign-ins', 'FAUCET_SIGNINS'],
  [redeems.length, REDEEM_RATE > 0 ? Math.ceil((REDEEM_RATE * span) / 60) + 1 : 0, 'redeems', 'FAUCET_REDEEMS'],
].filter(([have, want]) => have < want);
if (short.length) {
  throw new Error(`the plan needs more data than ${dir} holds: ${short.map(([have, want, what, knob]) => `${want} ${what}, not ${have} (${knob})`).join('; ')}`);
}

// Redeems wait for the faucet's last payout to land, up to minutes, so they
// run as a scenario of their own, outside the wallets' latency thresholds.
if (REDEEM_RATE > 0) {
  options.scenarios.redeem = {
    executor: 'constant-arrival-rate',
    rate: REDEEM_RATE,
    timeUnit: '1m',
    duration: `${span}s`,
    preAllocatedVUs: 10,
    maxVUs: 400,
    gracefulStop: '200s', // the faucet answers a claim within 180 s
    exec: 'redeem',
  };
  // No latency bound: exported so table.sh shows it. Every redeem the
  // faucet does not answer `busy` must be paid.
  options.thresholds['http_req_duration{name:redeem}'] = ['max>=0'];
  options.thresholds.redeems_ok = ['rate==1'];
  if (options.thresholds.http_req_duration) {
    for (const what of ['http_req_duration', 'http_req_failed']) {
      options.thresholds[`${what}{scenario:steady}`] = options.thresholds[what];
      delete options.thresholds[what];
    }
  }
}

export function setup() {
  return { today: get(`${U.faucet}/status`, 'setup').json('today') };
}

export function wallet(data) {
  const i = exec.scenario.iterationInTest;
  const n = Number(__ENV.LEVEL_BASE || 0) + i;
  get(`${U.faucet}/status`, 'status');
  const request = welcomes[n];
  // A ramp level past its stride would take the next level's rows.
  if (request === undefined || (__ENV.LEVEL_BASE !== undefined && i >= STRIDE)) {
    exhausted.add(1);
    return;
  }
  const res = http.post(`${U.welcome}/welcome`, JSON.stringify({ request, level: LEVEL }), {
    headers: json,
    tags: { name: 'welcome' },
    responseCallback: http.expectedStatuses(202, 503),
  });
  if (res.status === 503 && res.json('error') === 'full') full.add(1);
  else if (res.status === 503 && res.json('error') === 'empty') empty.add(1);
  else if (check(res, { 'welcome queued': (r) => r.status === 202 && r.json('payment_status') === 'new' })) {
    accepted.add(1);
    console.log(`welcome-accepted ${n}`);
  }
  http.post(`${U.welcome}/welcome-status`, JSON.stringify({ request }), {
    headers: json,
    tags: { name: 'welcome-status' },
  });
  if (SIGNIN_EVERY > 0 && n % SIGNIN_EVERY === 0) signIn(n / SIGNIN_EVERY, data.today);
}

// The sign-in a wallet's "Sign in with GitHub" starts, as the browser
// follows it.
function signIn(i, today) {
  const row = signins[i];
  if (row === undefined) {
    exhausted.add(1);
    return;
  }
  const [login, all] = row;
  const start = http.get(`${U.faucet}/login/github?tokens=${login}&first=${today}`, {
    headers: { 'Sec-Fetch-Site': 'same-origin' },
    redirects: 0,
    tags: { name: 'login' },
    responseCallback: http.expectedStatuses(303),
  });
  const cookie = (start.cookies.shielded_csv_faucet_state || [])[0];
  if (!check(start, { 'login redirects to the provider': (r) => r.status === 303 && cookie })) return;
  const authorize = http.get(`${start.headers.Location}&user=${FIRST_USER + i}`, {
    redirects: 0,
    tags: { name: 'authorize' },
    responseCallback: http.expectedStatuses(302),
  });
  if (!check(authorize, { 'provider signs in': (r) => r.status === 302 })) return;
  const back = http.get(authorize.headers.Location, {
    cookies: { shielded_csv_faucet_state: { value: cookie.value, replace: true } },
    redirects: 0,
    tags: { name: 'callback' },
    responseCallback: http.expectedStatuses(303),
  });
  if (!check(back, { 'sign-in issued': (r) => r.status === 303 && (r.headers.Location || '').includes('faucet=issued') })) return;
  const tokens = http.post(`${U.faucet}/tokens`, JSON.stringify({ tokens: all }), { headers: json, tags: { name: 'tokens' } });
  if (check(tokens, { 'tokens issued': (r) => r.status === 200 && r.json('tokens').length > 0 })) signedIn.add(1);
}

export function redeem() {
  const row = redeems[exec.scenario.iterationInTest];
  if (row === undefined) {
    exhausted.add(1);
    return;
  }
  const res = http.post(`${U.faucet}/redeem`, JSON.stringify({ token: row[0], request: row[1] }), {
    headers: json,
    tags: { name: 'redeem' },
    timeout: '200s',
  });
  let outcome = res.status ? `http ${res.status}` : 'timeout';
  try {
    outcome = res.json('outcome') || outcome;
  } catch (e) {
    // Not JSON: the status stands for the outcome.
  }
  if (res.status === 503 && outcome === 'busy') return busy.add(1);
  redeemedOk.add(outcome === 'paid');
  if (outcome === 'paid') {
    paid.add(1);
    console.log(`redeem-paid ${exec.scenario.iterationInTest}`);
  } else unpaid.add(1, { outcome: String(outcome) });
}
