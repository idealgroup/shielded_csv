// Does one service stall the others? Courier writers and readers (COURIER_VUS,
// 0 for none), wallet-style requests to the vRPC, archive, validator and
// explorer (WALLET_RATE per second) and POST /tx (SUBMIT_RATE per second) run
// together for DURATION seconds, while a canary asks each service's cheap
// /health 20 times a second. Thresholds: the canary's p99 and every route's p95.
// Run it with COURIER_VUS=0 for the baseline and again with the courier.
import { get, prng, U } from './lib.js';
import { run as vrpcRun } from './vrpc.js';
import { run as archiveRun } from './archive.js';
import { run as validatorRun } from './validator.js';
import { run as explorerRun } from './explorer.js';
import { run as courierRun, seedCourier } from './courier.js';
import { run as publisherRun } from './publisher.js';
import { chain } from './lib.js';

const rand = prng(__VU);
const duration = `${__ENV.DURATION || 30}s`;
const courierVus = Number(__ENV.COURIER_VUS ?? 32);
const canaryP99 = Number(__ENV.CANARY_P99_MS || 250);
const p95 = Number(__ENV.P95_MS || 500);
const services = ['publisher', 'vrpc', 'archive', 'validator', 'explorer', 'courier'];

const scenarios = {
  wallet: { executor: 'constant-arrival-rate', rate: Number(__ENV.WALLET_RATE || 50), timeUnit: '1s', duration, preAllocatedVUs: 50, maxVUs: 400, exec: 'wallet' },
  submit: { executor: 'constant-arrival-rate', rate: Number(__ENV.SUBMIT_RATE || 20), timeUnit: '1s', duration, preAllocatedVUs: 20, maxVUs: 200, exec: 'submit' },
  canary: { executor: 'constant-arrival-rate', rate: 20, timeUnit: '1s', duration, preAllocatedVUs: 10, maxVUs: 100, exec: 'canary' },
};
if (courierVus > 0) scenarios.courier = { executor: 'constant-vus', vus: courierVus, duration, exec: 'courier' };

const thresholds = {
  http_req_failed: [`rate<${__ENV.ERR_RATE || 0.01}`],
  checks: ['rate==1'],
  dropped_iterations: ['count==0'],
};
if (courierVus > 0) thresholds.corrupt_entries = ['count==0'];
for (const s of services) thresholds[`http_req_duration{name:health ${s}}`] = [`p(99)<${canaryP99}`];
for (const name of [
  'vrpc non-inclusion', 'vrpc inclusion', 'vrpc range', 'archive inclusion', 'archive range', 'archive range-end',
  'validator root', 'explorer blocks', 'explorer pending', 'publisher POST /tx',
]) thresholds[`http_req_duration{name:${name}}`] = [`p(95)<${p95}`];

export const options = { scenarios, thresholds, summaryTrendStats: ['avg', 'med', 'p(90)', 'p(95)', 'p(99)', 'max'] };

export function setup() {
  if (courierVus > 0) seedCourier();
  return chain();
}

export function wallet(c) {
  const r = rand();
  if (r < 0.45) vrpcRun(c);
  else if (r < 0.65) archiveRun(c);
  else if (r < 0.8) validatorRun(c);
  else explorerRun(c);
}
export function submit() { publisherRun(); }
export function courier() { courierRun(); }
export function canary() {
  for (const s of services) {
    get(`${U[s]}/health`, `health ${s}`);
  }
}
