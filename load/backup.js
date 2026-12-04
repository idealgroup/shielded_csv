// Account backups. MODE=ramp|steady: VUs race on the keys' compare-and-swap
// chains from data/cas.json (the load_data example): each upload names the
// backup it replaces, so of the VUs on a key one wins (204) and the others get
// 409, read the winner back and continue from it. MODE=fill: one first upload
// for each of the fill keys (4 KiB to 1 MiB) until the courier's backup cap
// answers 507, with reads of what it kept.
import http from 'k6/http';
import exec from 'k6/execution';
import { check } from 'k6';
import { Counter } from 'k6/metrics';
import { SharedArray } from 'k6/data';
import { U, DATA, plan, prng, unhex, get } from './lib.js';

const cas = new SharedArray('cas', () => JSON.parse(open(`${DATA}/cas.json`)));
const fillRows = new SharedArray('fill', () => JSON.parse(open(`${DATA}/fill.json`)));
// The GET authorization of each CAS and fill key, signed by load_data for the
// minutes after it runs (k6 cannot sign).
const casReads = new SharedArray('cas reads', () => JSON.parse(open(`${DATA}/signed.json`)).cas);
const fillReads = new SharedArray('fill reads', () => JSON.parse(open(`${DATA}/signed.json`)).fill);
const casKeys = Number(__ENV.CAS_KEYS || 64);
const casSteps = Number(__ENV.CAS_STEPS || 1000); // load_data's defaults
const content = new Uint8Array(open(`${DATA}/content.bin`, 'b'));
const rand = prng(__VU);
const won = new Counter('cas_won');
const lost = new Counter('cas_lost');
const stored = new Counter('backup_bytes_stored');
const full = new Counter('backup_507');
const corrupt = new Counter('corrupt_backups');

const fill = (__ENV.MODE || '') === 'fill';
export const options = fill
  ? {
      scenarios: { fill: { executor: 'shared-iterations', vus: 16, iterations: fillRows.length, maxDuration: '10m', exec: 'fillStore' } },
      thresholds: { backup_507: ['count>0'], corrupt_backups: ['count==0'], http_req_failed: ['rate==0'] },
      summaryTrendStats: ['avg', 'med', 'p(95)', 'p(99)', 'max'],
    }
  : plan(['backup PUT cas', 'backup GET backup'], 'run', { checks: ['rate==1'], corrupt_backups: ['count==0'] });

function upload(previous, signature, length) {
  const body = new Uint8Array(96 + length);
  body.set(unhex(previous), 0);
  body.set(unhex(signature), 32);
  body.set(content.subarray(0, length), 96);
  return body.buffer;
}

function sameBackup(res, length) {
  const got = new Uint8Array(res.body);
  return got.length === length && got.every((b, i) => b === content[i]);
}

// Where each VU believes its key's chain stands.
const next = {};

export function run() {
  const index = (exec.vu.idInTest - 1) % casKeys;
  const key = cas[index * casSteps][0];
  const step = next[index] || 0;
  if (step < casSteps) {
    const [, , previous, signature, length] = cas[index * casSteps + step];
    const res = http.put(`${U.courier}/backup/${key}`, upload(previous, signature, length), {
      tags: { name: 'backup PUT cas' },
      responseCallback: http.expectedStatuses(204, 409),
    });
    if (res.status === 204) {
      won.add(1);
      next[index] = step + 1;
      return;
    }
    check(res, { 'a lost race is 409': (r) => r.status === 409 });
    lost.add(1);
  }
  const res = get(`${U.courier}/backup/${key}`, 'backup GET backup', { headers: { Authorization: casReads[index] }, responseType: 'binary' });
  if (res.status === 200) {
    // Step s is the backup of length 8192 + s.
    const length = res.body.byteLength;
    check(res, { 'a held backup is one a writer sent': (r) => sameBackup(r, length) && length >= 8192 }) || corrupt.add(1);
    next[index] = length - 8192 + 1;
  }
}

export function fillStore() {
  const n = exec.scenario.iterationInTest;
  const [key, signature, length] = fillRows[n];
  const res = http.put(`${U.courier}/backup/${key}`, upload('00'.repeat(32), signature, length), {
    tags: { name: 'backup PUT fill' },
    responseCallback: http.expectedStatuses(204, 507),
  });
  if (res.status === 507) full.add(1);
  if (res.status === 204) {
    stored.add(Math.max(length + 8, 4096));
    if (rand() < 0.1) {
      const back = get(`${U.courier}/backup/${key}`, 'backup GET fill', { headers: { Authorization: fillReads[n] }, responseType: 'binary' });
      check(back, { 'read back what was stored': (r) => sameBackup(r, length) }) || corrupt.add(1);
    }
  }
}
