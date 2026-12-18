// Publisher: POST /tx of pre-generated valid signed sigils (data/sigils.json,
// from the load_data example), GET /health and /status. Sigils are anchored at
// the genesis root, which a node accepts for A=100 blocks: keep a run short.
// A sigil is new once per node: after FIRST_SIGIL + the sigils a run submits
// the file wraps, and a sigil sent again is `409 in-ledger` or accepted again,
// counted apart like `429 backlogged`, the node's own bound.
import http from 'k6/http';
import exec from 'k6/execution';
import { check } from 'k6';
import { Counter } from 'k6/metrics';
import { SharedArray } from 'k6/data';
import { U, DATA, plan, unhex, get } from './lib.js';

export const sigils = new SharedArray('sigils', () => JSON.parse(open(`${DATA}/sigils.json`)));
export const first = Number(__ENV.FIRST_SIGIL || 5000); // the seed script uses the first 3000
const backlogged = new Counter('backlogged');
const resent = new Counter('resent_409');
const accepted = new Counter('accepted');
// Receipt::to_bytes: BIP340 on L1, leanXMSS under validator sequencing.
const receiptBytes = __ENV.SEQUENCING === 'validator' ? 1637 : 64;

export const options = plan(['publisher POST /tx', 'publisher GET /status', 'publisher GET /health'], 'run', { checks: ['rate==1'] });

export function run() {
  const n = first + Number(__ENV.LEVEL_BASE || 0) + exec.scenario.iterationInTest;
  postTransaction(n, sigils[n % sigils.length][1]);
  diagnostics(n);
}

export function postTransaction(n, transaction, requireReceipt = false) {
  const res = http.post(`${U.publisher}/tx`, unhex(transaction).buffer, {
    tags: { name: 'publisher POST /tx' },
    responseCallback: requireReceipt ? http.expectedStatuses(200) : http.expectedStatuses(200, 409, 429),
    responseType: 'binary',
  });
  if (res.status === 429) backlogged.add(1);
  else if (res.status === 409) resent.add(1);
  if (requireReceipt || ![409, 429].includes(res.status)) {
    const correctLength = check(res, {
      [`accepted with a ${receiptBytes}-byte receipt`]: (r) => r.status === 200 && r.body.byteLength === receiptBytes,
    });
    if (correctLength) accepted.add(1);
  }
  return res;
}

// For every tenth transaction, the publisher's /status and /health. The
// spike asks them only after a transaction's receipt is verified, so that
// they cannot delay its outcome.
export function diagnostics(n) {
  if (n % 10 === 0) {
    get(`${U.publisher}/status`, 'publisher GET /status');
    get(`${U.publisher}/health`, 'publisher GET /health');
  }
}
