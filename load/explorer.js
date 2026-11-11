// Explorer: what the block explorer page loads.
import { U, plan, expect, prng, pick, get, chain } from './lib.js';

expect(200, 404);
const rand = prng(__VU);

export const options = plan(['explorer status', 'explorer blocks', 'explorer blocks page', 'explorer pending', 'explorer bundle', 'explorer publication']);
export const setup = chain;

export function run(c) {
  const r = rand();
  if (r < 0.2) get(`${U.explorer}/status`, 'explorer status');
  else if (r < 0.5) get(`${U.explorer}/blocks?limit=20`, 'explorer blocks');
  else if (r < 0.7) get(`${U.explorer}/blocks?before=${1 + Math.floor(rand() * 20)}&limit=20`, 'explorer blocks page');
  else if (r < 0.85) get(`${U.explorer}/pending`, 'explorer pending');
  else if (r < 0.95) get(`${U.explorer}/bundle/${pick(rand, c.txids)}`, 'explorer bundle');
  else get(`${U.explorer}/publication/${pick(rand, c.nullifiers)}`, 'explorer publication');
}
