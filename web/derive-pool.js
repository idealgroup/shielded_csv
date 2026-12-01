// Argon2id derivations (client/src/argon2-key.js) on `size` threads of their
// own, so a key (16 MiB, about 27 ms) never holds up the server's main
// thread, and no more than `size` are derived at once: the rest wait their
// turn in order. A thread that dies fails what it was deriving and is
// replaced. A thread holds the process open exactly while it derives, so a
// caller awaiting a key is never left without a live event loop, and an idle
// pool keeps no process alive.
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
    worker.unref();
    return worker;
  };
  // Idle threads keep no process alive (listening for messages would); a
  // busy one does, or nothing else may hold the loop open until its answer
  // comes back. Jobs waiting in the queue are covered by the busy threads.
  const next = (worker) => {
    const job = queue.shift();
    if (!job) {
      worker.unref();
      return idle.push(worker);
    }
    worker.job = job;
    worker.ref();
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
