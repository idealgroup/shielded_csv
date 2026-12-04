// Courier mailboxes, as wallets use them: post a coin proof (PROOF_KB, default
// 200 KB) or an announcement (1 KB) behind the mailbox's opening, list a
// mailbox and fetch an entry, both signed. k6 can neither sign (BIP340) nor
// open the sealed list, so the load_data example signs the reads ahead
// (data/signed.json, good for about nine minutes after it runs, which
// profile.sh does just before starting the node) and setup posts two known
// 1 KiB entries to each mailbox for the reads to fetch and compare.
// MODE=hot: many writers and readers on one mailbox, which must accept exactly
// 64 posts (the cap). MODE=fill: coin proofs into the mailboxes until the
// store cap (STORE_MB, default 1024) answers `store full`, with reads of the
// known entries. A full mailbox or store answers 507: counted, not an error.
import http from 'k6/http';
import exec from 'k6/execution';
import { check, fail } from 'k6';
import { Counter } from 'k6/metrics';
import { SharedArray } from 'k6/data';
import { U, DATA, plan, prng, pick, unhex, get } from './lib.js';

const signed = (part) => new SharedArray(part, () => JSON.parse(open(`${DATA}/signed.json`))[part]);
// [mailbox, opening, list auth, then offset, id, fetch auth for each known entry]
const boxes = signed('mailboxes');
const hotBox = signed('hot'); // [mailbox, opening, list auth]
const content = new Uint8Array(open(`${DATA}/content.bin`, 'b'));
const ENTRY = 1024;
const PROOF_BYTES = Number(__ENV.PROOF_KB || 200) * 1024;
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
      thresholds: { hot_created: ['count==64'], http_req_failed: ['rate==0'] },
    }
  : plan(names, 'run', { checks: ['rate==1'], corrupt_entries: ['count==0'] });

// Post the known entries, in batches; each must come back under its id.
export function seedCourier() {
  const posts = [];
  for (const box of boxes) {
    for (let i = 3; i < box.length; i += 3) {
      const offset = Number(box[i]);
      posts.push({ box, id: box[i + 1], body: withOpening(box[1], content.subarray(offset, offset + ENTRY)) });
    }
  }
  for (let i = 0; i < posts.length; i += 50) {
    const batch = posts.slice(i, i + 50);
    const responses = http.batch(batch.map((p) => ['POST', `${U.courier}/${p.box[0]}`, p.body, { tags: { name: 'setup' } }]));
    responses.forEach((res, j) => {
      if (res.status !== 201 || res.json('id') !== batch[j].id) fail(`seeding the courier: ${res.status} ${res.body}`);
    });
  }
}

export function setup() {
  if (!hot) seedCourier();
}

function withOpening(opening, envelope) {
  const body = new Uint8Array(64 + envelope.length);
  body.set(unhex(opening), 0);
  body.set(envelope, 64);
  return body.buffer;
}

// One buffer per size per VU; the opening and a header unique to this VU and
// iteration are written into it before each post, so every post is new.
const buffers = {};
function post(box, size, name) {
  const buf = buffers[size] || (buffers[size] = new Uint8Array(64 + size));
  buf.set(unhex(box[1]), 0);
  const view = new DataView(buf.buffer, 64);
  view.setUint32(0, __VU);
  view.setUint32(4, exec.vu.iterationInScenario);
  view.setUint32(8, Math.floor(rand() * 4294967296));
  const res = http.post(`${U.courier}/${box[0]}`, buf.buffer, {
    tags: { name },
    responseCallback: http.expectedStatuses(201, 507),
  });
  if (res.status === 507) {
    refused.add(1);
    if (res.body.includes('store full')) storeFull.add(1);
  }
  return res;
}

function list(box, name) {
  return get(`${U.courier}/${box[0]}`, name, { headers: { Authorization: box[2] }, responseType: 'binary' });
}

// Fetch one of the box's known entries and compare it with what was posted.
function fetchKnown(box) {
  const i = 3 + 3 * Math.floor(rand() * ((box.length - 3) / 3));
  const offset = Number(box[i]);
  const res = get(`${U.courier}/${box[0]}/${box[i + 1]}`, 'courier GET entry', {
    headers: { Authorization: box[i + 2] },
    responseType: 'binary',
  });
  const expected = content.subarray(offset, offset + ENTRY);
  const same = (r) => {
    if (r.status !== 200 || r.body.byteLength !== ENTRY) return false;
    const got = new Uint8Array(r.body);
    return got.every((b, k) => b === expected[k]);
  };
  check(res, { 'entry is what was posted': same }) || corrupt.add(1);
}

export function run() {
  const box = pick(rand, boxes);
  const r = rand();
  if (r < 0.05) return post(box, PROOF_BYTES, 'courier POST proof');
  if (r < 0.5) return post(box, ENTRY, 'courier POST note');
  list(box, 'courier GET list');
  fetchKnown(box);
}

export function hotMailbox() {
  if (exec.vu.idInTest % 2 === 0) {
    const res = post(hotBox, ENTRY, 'courier POST hot');
    if (res.status === 201) hotCreated.add(1);
  } else {
    list(hotBox, 'courier GET hot list');
  }
}

// Proofs spread over the mailboxes (62 free entries each, so 500 hold 31,000).
export function fillStore() {
  const n = exec.scenario.iterationInTest;
  const box = boxes[n % boxes.length];
  post(box, PROOF_BYTES, 'courier POST proof');
  if (n % 20 === 0) {
    list(box, 'courier GET list');
    fetchKnown(box);
  }
}
