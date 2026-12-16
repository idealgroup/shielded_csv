// Solves the web server's /create challenges for k6, which cannot run
// Argon2id: POST /solve with a challenge, get back `{ challenge, solution }`
// as the browser sends it. The same path as the browser's
// (web/client/src/captcha-worker.js): altcha-lib's solveChallenge over
// web/'s Argon2id, each challenge on one worker thread of `threads`. The
// device's time is k6's to wait (spike.js, SOLVE_SECS): this only makes the
// answer, so run it with a small CAPTCHA_COUNTER (profile.sh does).
//
//   node load/solver.mjs <port> [threads]
import http from 'node:http';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { Worker, isMainThread, parentPort } from 'node:worker_threads';

const web = path.join(path.dirname(fileURLToPath(import.meta.url)), '..', 'web');

if (!isMainThread) {
  const { solveChallenge } = await import(pathToFileURL(path.join(web, 'node_modules/altcha-lib/dist/esm/v2/pow.js')));
  const { deriveKey } = await import(pathToFileURL(path.join(web, 'client/src/argon2-key.js')));
  parentPort.on('message', async ({ id, challenge }) => {
    try {
      const solution = await solveChallenge({ challenge, deriveKey, counterStart: 0, counterStep: 1, timeout: 0 });
      parentPort.postMessage({ id, solution });
    } catch (e) {
      parentPort.postMessage({ id, error: String(e) });
    }
  });
} else {
  const port = Number(process.argv[2] || 18310);
  const threads = Number(process.argv[3] || 4);
  const idle = [];
  const queue = [];
  const waiting = new Map();
  let next = 0;
  const run = (worker) => {
    const job = queue.shift();
    if (!job) return idle.push(worker);
    worker.postMessage(job);
  };
  for (let i = 0; i < threads; i++) {
    const worker = new Worker(fileURLToPath(import.meta.url));
    worker.on('message', ({ id, solution, error }) => {
      waiting.get(id)(solution, error);
      waiting.delete(id);
      run(worker);
    });
    idle.push(worker);
  }
  const solve = (challenge) =>
    new Promise((resolve, reject) => {
      const id = next++;
      waiting.set(id, (solution, error) => (solution ? resolve(solution) : reject(new Error(error || 'unsolved'))));
      queue.push({ id, challenge });
      if (idle.length) run(idle.pop());
    });

  http
    .createServer(async (req, res) => {
      if (req.method === 'GET' && req.url === '/health') return res.end('ok');
      if (req.method !== 'POST' || req.url !== '/solve') return res.writeHead(404).end();
      let body = '';
      for await (const chunk of req) body += chunk;
      try {
        const challenge = JSON.parse(body);
        const solution = await solve(challenge);
        res.writeHead(200, { 'Content-Type': 'application/json' });
        res.end(JSON.stringify({ challenge, solution }));
      } catch (e) {
        res.writeHead(500).end(String(e));
      }
    })
    .listen(port, '127.0.0.1', () => console.log(`solver on 127.0.0.1:${port}, ${threads} threads`));
}
