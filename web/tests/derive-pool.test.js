import assert from "node:assert/strict";
import test from "node:test";
import { derivePool } from "../derive-pool.js";
import { deriveKey } from "../client/src/argon2-key.js";

const parameters = { algorithm: "ARGON2ID", cost: 1, memoryCost: 16_384, keyLength: 32 };
const salt = new Uint8Array(16).fill(1);

test("the pool derives the keys the solver does, off the main thread", async () => {
  const pooled = derivePool(2);
  const passwords = Array.from({ length: 6 }, (_, i) => new Uint8Array(20).fill(i));
  // Six 16 MiB keys on two threads take well over 50 ms; the main thread
  // answers a timer all the while.
  const derived = Promise.all(passwords.map(password => pooled(parameters, salt, password)));
  const started = performance.now();
  await new Promise(resolve => setTimeout(resolve, 0));
  const late = performance.now() - started;
  const keys = await derived;
  assert.ok(late < 20, `the main thread waited ${late.toFixed(1)} ms`);
  for (const [i, { derivedKey }] of keys.entries()) {
    assert.deepEqual(derivedKey, (await deriveKey(parameters, salt, passwords[i])).derivedKey);
  }
  await assert.rejects(pooled({ ...parameters, algorithm: "PBKDF2/SHA-256" }, salt, passwords[0]), /unsupported algorithm/);
  assert.ok((await pooled(parameters, salt, passwords[0])).derivedKey, "a failed derivation leaves its thread working");
});
