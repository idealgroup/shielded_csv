// Argon2id derivations (client/src/argon2-key.js) on `size` threads of their
// own, so a key (16 MiB, about 27 ms) never holds up the server's main
// thread, and no more than `size` are derived at once: the rest wait their
// turn in order. A thread that dies fails what it was deriving and is
// replaced.
import { Worker } from "node:worker_threads";

export function derivePool(size) {
  const idle = [];
  const queue = [];
  const spawn = () => {
    const worker = new Worker(new URL("./derive-worker.js", import.meta.url));
    worker.on("message", ({ derivedKey, error }) => {
      const { resolve, reject } = worker.job;
      worker.job = null;
      if (error) reject(new Error(error));
      else resolve({ parameters: {}, derivedKey });
      next(worker);
    });
    worker.on("error", (e) => worker.job?.reject(e));
    worker.on("exit", () => {
      worker.job?.reject(new Error("the derivation thread stopped"));
      idle.splice(idle.indexOf(worker) >>> 0, 1);
      next(spawn());
    });
    // Idle threads keep no process alive (listening for messages would).
    worker.unref();
    return worker;
  };
  const next = (worker) => {
    const job = queue.shift();
    if (!job) return idle.push(worker);
    worker.job = job;
    worker.postMessage(job.message);
  };
  for (let i = 0; i < size; i++) idle.push(spawn());
  // ALTCHA's deriveKey, over the pool, and how many derivations wait for a
  // thread (`pending`).
  const deriveKey = (parameters, salt, password) =>
    new Promise((resolve, reject) => {
      queue.push({ message: { parameters, salt, password }, resolve, reject });
      const worker = idle.shift();
      if (worker) next(worker);
    });
  deriveKey.pending = () => queue.length;
  return deriveKey;
}
