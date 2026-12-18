// Seeds the chain the read-service scripts ask about: posts the first
// SEED_SIGILS (default 3000) sigils of data/sigils.json to the publisher and
// waits until the node has published them all. Under validator sequencing a
// block is sequenced before its batch is posted and lands, and only then
// does the explorer index its transactions and publications: it waits for
// that too, so the read scripts find them.
import http from 'k6/http';
import exec from 'k6/execution';
import { sleep, fail } from 'k6';
import { SharedArray } from 'k6/data';
import { U, DATA, unhex } from './lib.js';

const sigils = new SharedArray('sigils', () => JSON.parse(open(`${DATA}/sigils.json`)));
const count = Number(__ENV.SEED_SIGILS || 3000);
// A short sigils.json would leave the last iterations without a sigil: they
// would throw, which no threshold counts, and the run would start with less
// history than asked.
if (sigils.length < count) {
  throw new Error(`the plan needs more data than it has: ${count} sigils, not ${sigils.length} (SEED_SIGILS, or LOAD_SIGILS to generate more)`);
}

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
  // The newest block once every seeded sigil is in one; under validator
  // sequencing it must then land.
  let last = null;
  for (let i = 0; i < 600; i++) {
    if (last === null) {
      // The publisher's /status counts only queued sigils. Its last bundle
      // can still be in flight after that count reaches zero.
      const pending = http.get(`${U.explorer}/pending`).json();
      const status = http.get(`${U.explorer}/status`).json();
      if (pending.queued.length === 0 && pending.in_flight === null && status.shielded_blocks > 0) {
        if (status.sequencing !== 'validator') return;
        last = http.get(`${U.explorer}/blocks?limit=1`).json()[0].number;
      }
    } else {
      const [block] = http.get(`${U.explorer}/blocks?before=${last + 1}&limit=1`).json();
      if (block && block.state === 'l1_confirmed') return;
    }
    sleep(1);
  }
  fail(`the node did not publish the seeded sigils within 600 s${last === null ? '' : `: block ${last} has not landed`}`);
}
