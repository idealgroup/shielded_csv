// The courier's open-tab capacity on its own: signed POST /list at each of
// LEVELS lists a second (default 1000,2000,4000,8000,16000), each level for
// STEP_SECS (20). A visible wallet tab lists its mailboxes once a second, so
// a level is that many tabs open at once. load_data's bodies, four mailboxes
// each (signed.json `lists`, good for about nine minutes after it runs). A
// level holds while p95 stays under P95_MS (500), fewer than ERR_RATE (1%)
// fail and k6 drops fewer than DROP_RATE (1%) of the level's lists, so it
// served about the rate it was asked; load/table.sh says which held and the
// rate served (lists that did not fail, a second of STEP_SECS, which the
// summary records as step_secs), profile.sh the node's CPU and fds.
import http from 'k6/http';
import exec from 'k6/execution';
import { SharedArray } from 'k6/data';
import { Gauge } from 'k6/metrics';
import { U, DATA, unhex } from './lib.js';

const levels = (__ENV.LEVELS || '1000,2000,4000,8000,16000').split(',').map(Number);
const STEP = Number(__ENV.STEP_SECS || 20);
const GRACE = Number(__ENV.GRACE_SECS || 5);
const P95_MS = Number(__ENV.P95_MS || 500);
const ERR_RATE = Number(__ENV.ERR_RATE || 0.01);
const DROP_RATE = Number(__ENV.DROP_RATE || 0.01);
const lists = new SharedArray('lists', () => JSON.parse(open(`${DATA}/signed.json`)).lists);

const scenarios = {};
const thresholds = {};
levels.forEach((rate, i) => {
  const name = `tabs${rate}`;
  const maxVUs = Number(__ENV.VUS_MAX || 4000);
  scenarios[name] = {
    executor: 'constant-arrival-rate',
    rate,
    timeUnit: '1s',
    duration: `${STEP}s`,
    startTime: `${i * (STEP + GRACE + 2)}s`,
    gracefulStop: `${GRACE}s`,
    preAllocatedVUs: Math.min(rate, 500, maxVUs),
    maxVUs,
    exec: 'tab',
  };
  thresholds[`http_req_duration{scenario:${name}}`] = [`p(95)<${P95_MS}`];
  thresholds[`http_req_failed{scenario:${name}}`] = [`rate<${ERR_RATE}`];
  thresholds[`http_reqs{scenario:${name}}`] = ['count>=0'];
  thresholds[`dropped_iterations{scenario:${name}}`] = [`count<${Math.max(1, Math.ceil(DROP_RATE * rate * STEP))}`];
});

export const options = { scenarios, thresholds, summaryTrendStats: ['avg', 'med', 'p(95)', 'p(99)', 'max'] };

// The level's length, recorded for table.sh's rates.
const stepSecs = new Gauge('step_secs');
export function setup() {
  stepSecs.add(STEP);
}

// Bodies as binary once per VU, not decoded from hex on every request.
const bodies = [];
export function tab() {
  const i = exec.scenario.iterationInTest % lists.length;
  bodies[i] = bodies[i] || unhex(lists[i]).buffer;
  http.post(`${U.courier}/list`, bodies[i], { tags: { name: 'courier POST list' } });
}
