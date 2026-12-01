// ALTCHA's key derivation for ARGON2ID challenges, over hash-wasm's
// Argon2id (WebAssembly), so the server and the browser's solver derive the
// same keys. Argon2id fills `memoryCost` KiB for each key, which takes a GPU
// most of the lead it has over a CPU on PBKDF2.
import { argon2id } from "hash-wasm";

export async function deriveKey({ algorithm, cost, memoryCost, parallelism = 1, keyLength = 32 }, salt, password) {
  if (algorithm !== "ARGON2ID") throw new Error(`unsupported algorithm ${algorithm}`);
  const derivedKey = await argon2id({
    password, salt, iterations: cost, memorySize: memoryCost, parallelism, hashLength: keyLength, outputType: "binary",
  });
  return { parameters: {}, derivedKey };
}
