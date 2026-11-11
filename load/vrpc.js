// vRPC, as a wallet asks it: non-inclusion of a fresh nullifier, inclusion of a
// seeded one, a range from an older root, consistency between roots, the
// publication lookups (404 on the memory DA, which has no transactions), status.
import { U, plan, expect, prng, pick, get, chain, hex32 } from './lib.js';

expect(200, 404);
const rand = prng(__VU);

export const options = plan(['vrpc non-inclusion', 'vrpc inclusion', 'vrpc range', 'vrpc consistency', 'vrpc publication', 'vrpc status']);
export const setup = chain;

export function run(c) {
  const r = rand();
  const fresh = hex32(Math.floor(rand() * 2 ** 48) + 2 ** 49);
  if (r < 0.3) get(`${U.vrpc}/non-inclusion/${fresh}`, 'vrpc non-inclusion');
  else if (r < 0.55) get(`${U.vrpc}/inclusion/${pick(rand, c.nullifiers)}`, 'vrpc inclusion');
  else if (r < 0.7) get(`${U.vrpc}/non-inclusion-range/${fresh}/${pick(rand, c.roots)}`, 'vrpc range');
  else if (r < 0.8) get(`${U.vrpc}/consistency-roots/${c.roots[0]}/${c.roots[c.roots.length - 1]}`, 'vrpc consistency');
  else if (r < 0.9) get(`${U.vrpc}/publications/${pick(rand, c.roots)}`, 'vrpc publication');
  else get(`${U.vrpc}/status`, 'vrpc status');
}
