// Courier mailboxes, as wallets use them: post a coin proof (PROOF_KB, default
// 200 KB) or an announcement (1 KB), list a mailbox, fetch an entry. MODE=hot:
// many writers and readers on one mailbox, which must accept exactly 64 posts
// (the cap). MODE=fill: coin proofs into 500 mailboxes until the store cap
// (STORE_MB, default 1024) answers `store full`, then reads of what it holds.
// A full mailbox or store answers 507: counted, not an error.
import http from 'k6/http';
import exec from 'k6/execution';
import { check } from 'k6';
import { Counter } from 'k6/metrics';
import { U, plan, prng, pick, hex32, get } from './lib.js';

const ADDRS = Number(__ENV.ADDRS || 500);
const PROOF = new Uint8Array(Number(__ENV.PROOF_KB || 200) * 1024);
const NOTE = new Uint8Array(1024);
const rand = prng(__VU);
const refused = new Counter('refused_507');
const hotCreated = new Counter('hot_created');
const corrupt = new Counter('corrupt_entries');
const storeFull = new Counter('store_full_507');

const names = ['courier POST proof', 'courier POST note', 'courier GET list', 'courier GET entry'];
const mode = __ENV.MODE || '';
const hot = mode === 'hot';
const storeMb = Number(__ENV.STORE_MB || 1024);
export const options = mode === 'fill'
  ? {
      scenarios: {
        fill: { executor: 'shared-iterations', vus: 16, iterations: Math.ceil((storeMb * 1.15 * 1024) / Number(__ENV.PROOF_KB || 200)), maxDuration: '30m', exec: 'fillStore' },
      },
      thresholds: { store_full_507: ['count>0'], corrupt_entries: ['count==0'], http_req_failed: ['rate==0'] },
      summaryTrendStats: ['avg', 'med', 'p(95)', 'p(99)', 'max'],
    }
  : hot
  ? {
      scenarios: { hot: { executor: 'constant-vus', vus: 32, duration: `${__ENV.DURATION || 10}s`, exec: 'hotMailbox' } },
      thresholds: { hot_created: ['count==64'], corrupt_entries: ['count==0'], http_req_failed: ['rate==0'] },
    }
  : plan(names, 'run', { checks: ['rate==1'], corrupt_entries: ['count==0'] });

export function setup() {
  return { hot: hex32(Math.floor(Date.now() / 1000) * 1000 + 7) };
}

// A body that is unique to this VU and iteration, so every post is new.
function body(buf) {
  new DataView(buf.buffer).setUint32(0, __VU);
  new DataView(buf.buffer).setUint32(4, exec.vu.iterationInScenario);
  new DataView(buf.buffer).setUint32(8, Math.floor(rand() * 4294967296));
  return buf.buffer;
}

function post(address, buf, name) {
  const res = http.post(`${U.courier}/${address}`, body(buf), {
    tags: { name },
    // A repeated body is a successful deduplicated post (200).
    responseCallback: http.expectedStatuses(200, 201, 507),
  });
  if (res.status === 507) {
    refused.add(1);
    if (res.body.includes('store full')) storeFull.add(1);
  }
  return res;
}

export function run() {
  const address = hex32(0xc0de0000 + Math.floor(rand() * ADDRS));
  const r = rand();
  if (r < 0.05) return post(address, PROOF, 'courier POST proof');
  if (r < 0.5) return post(address, NOTE, 'courier POST note');
  const list = get(`${U.courier}/${address}`, 'courier GET list');
  const entries = list.status === 200 ? list.json('entries') : [];
  if (entries.length > 0) {
    const entry = pick(rand, entries);
    const res = get(`${U.courier}/${address}/${entry.id}`, 'courier GET entry', { responseType: 'binary' });
    check(res, { 'entry has its listed size': (x) => x.status === 200 && x.body.byteLength === entry.size }) || corrupt.add(1);
  }
}

export function hotMailbox(data) {
  if (exec.vu.idInTest % 2 === 0) {
    const res = post(data.hot, NOTE, 'courier POST hot');
    if (res.status === 201) hotCreated.add(1);
  } else {
    const list = get(`${U.courier}/${data.hot}`, 'courier GET hot list');
    const entries = list.status === 200 ? list.json('entries') : [];
    if (entries.length > 64) corrupt.add(1);
    if (entries.length > 0) get(`${U.courier}/${data.hot}/${pick(rand, entries).id}`, 'courier GET hot entry');
  }
}

// Proofs spread over mailboxes (64 entries each, so 500 hold 32000).
export function fillStore() {
  const n = exec.scenario.iterationInTest;
  const address = hex32(0xf1110000 + (n % ADDRS));
  post(address, PROOF, 'courier POST proof');
  if (n % 20 === 0) {
    const entries = get(`${U.courier}/${address}`, 'courier GET list').json('entries');
    for (const entry of entries.slice(0, 1)) {
      const res = get(`${U.courier}/${address}/${entry.id}`, 'courier GET entry', { responseType: 'binary' });
      check(res, { 'entry has its listed size': (x) => x.status === 200 && x.body.byteLength === entry.size }) || corrupt.add(1);
    }
  }
}
