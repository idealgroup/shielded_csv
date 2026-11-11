// Archive: full-history inclusion and range requests, the ones that walk
// history (an anchor far behind the tip, and an end root between).
import { U, plan, expect, prng, pick, get, chain, hex32 } from './lib.js';

expect(200, 404);
const rand = prng(__VU);

export const options = plan(['archive inclusion', 'archive range', 'archive range-end', 'archive consistency', 'archive status']);
export const setup = chain;

export function run(c) {
  const r = rand();
  const fresh = hex32(Math.floor(rand() * 2 ** 48) + 2 ** 49);
  if (r < 0.3) get(`${U.archive}/inclusion/${pick(rand, c.nullifiers)}`, 'archive inclusion');
  else if (r < 0.6) get(`${U.archive}/non-inclusion-range/${fresh}/${c.roots[0]}`, 'archive range');
  else if (r < 0.8) get(`${U.archive}/non-inclusion-range/${fresh}/${c.roots[0]}/${pick(rand, c.roots)}`, 'archive range-end');
  else if (r < 0.9) get(`${U.archive}/consistency-roots/${c.roots[0]}/${c.roots[c.roots.length - 1]}`, 'archive consistency');
  else get(`${U.archive}/status`, 'archive status');
}
