// The web app's server (web/server.js, started by profile.sh's WEB=1 or by
// hand: `PORT=18300 node server.js` in web/ after `npm run build`): the page,
// the metrics, and POST /create, which past a client's free creates answers
// with a proof-of-work challenge it has to compute.
import http from 'k6/http';
import { check } from 'k6';
import { U, plan, prng, get } from './lib.js';

const rand = prng(__VU);

export const options = plan(['web GET /', 'web GET /metrics', 'web POST /create']);

export function run() {
  const r = rand();
  if (r < 0.5) get(`${U.web}/`, 'web GET /');
  else if (r < 0.7) get(`${U.web}/metrics`, 'web GET /metrics');
  else {
    const res = http.post(`${U.web}/create`, JSON.stringify({ request: 'load' }), {
      headers: { 'Content-Type': 'application/json' },
      tags: { name: 'web POST /create' },
      responseCallback: http.expectedStatuses(200),
    });
    check(res, { 'create answers': (x) => x.status === 200 });
  }
}
