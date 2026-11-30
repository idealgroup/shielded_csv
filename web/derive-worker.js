// One of derive-pool.js's threads: derives the Argon2id keys it is sent.
import { parentPort } from "node:worker_threads";
import { deriveKey } from "./client/src/argon2-key.js";

parentPort.on("message", async ({ parameters, salt, password }) => {
  try {
    const { derivedKey } = await deriveKey(parameters, salt, password);
    parentPort.postMessage({ derivedKey });
  } catch (e) {
    parentPort.postMessage({ error: String(e?.message ?? e) });
  }
});
