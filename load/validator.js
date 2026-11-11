// Validator: attestation of a root the ledger has had (200), one it has not (404).
import { U, plan, expect, prng, pick, get, chain, hex32 } from './lib.js';

expect(200, 404);
const rand = prng(__VU);

export const options = plan(['validator root', 'validator unknown root', 'validator status']);
export const setup = chain;

export function run(c) {
  const r = rand();
  if (r < 0.7) get(`${U.validator}/root/${pick(rand, c.roots)}`, 'validator root');
  else if (r < 0.9) get(`${U.validator}/root/${hex32(Math.floor(rand() * 2 ** 48))}`, 'validator unknown root');
  else get(`${U.validator}/status`, 'validator status');
}
