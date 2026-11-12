// Seeds the chain the read-service scripts ask about: posts the first
// SEED_SIGILS (default 3000) sigils of data/sigils.json to the publisher and
// waits until the node has published them all.
import http from 'k6/http';
import exec from 'k6/execution';
import { sleep, fail } from 'k6';
import { SharedArray } from 'k6/data';
import { U, DATA, unhex } from './lib.js';

const sigils = new SharedArray('sigils', () => JSON.parse(open(`${DATA}/sigils.json`)));
const count = Number(__ENV.SEED_SIGILS || 3000);

export const options = {
  scenarios: { seed: { executor: 'shared-iterations', vus: 8, iterations: count, maxDuration: '10m' } },
  thresholds: { http_req_failed: ['rate==0'] },
  teardownTimeout: '10m',
};

export default function () {
  const body = unhex(sigils[exec.scenario.iterationInTest][1]).buffer;
  http.post(`${U.publisher}/tx`, body, {
    tags: { name: 'POST /tx' },
    responseCallback: http.expectedStatuses(200),
  });
}

export function teardown() {
  for (let i = 0; i < 600; i++) {
    // The publisher's /status counts only queued sigils. Its last bundle
    // can still be in flight after that count reaches zero.
    const pending = http.get(`${U.explorer}/pending`).json();
    const blocks = http.get(`${U.explorer}/status`).json('shielded_blocks');
    if (pending.queued.length === 0 && pending.in_flight === null && blocks > 0) return;
    sleep(1);
  }
  fail('the publisher did not publish the seeded sigils within 600 s');
}
