// A stand-in for GitHub's OAuth app, for load/faucet.js: the faucet reaches
// it through [faucet.github] auth_url, token_url and userinfo_url, so no
// production code path changes. /authorize signs in whoever `user` names at
// once, /token checks the client secret and the PKCE (S256) verifier, and
// /user answers GitHub's way with an account made long ago.
//
//   node load/oauth-mock.mjs <port> [client_secret]
import { createServer } from 'node:http';
import { createHash, randomBytes } from 'node:crypto';

const port = Number(process.argv[2] || 18150);
const secret = process.argv[3] || 'load-secret';
// Code -> [user, challenge]; a code is taken once, as a provider's is.
const codes = new Map();

function send(res, status, body, headers = {}) {
  res.writeHead(status, { 'content-type': 'application/json', ...headers });
  res.end(JSON.stringify(body));
}

function read(req) {
  return new Promise((resolve, reject) => {
    const chunks = [];
    req.on('data', (c) => chunks.push(c));
    req.on('end', () => resolve(Buffer.concat(chunks).toString()));
    req.on('error', reject);
  });
}

const server = createServer(async (req, res) => {
  const url = new URL(req.url, 'http://mock');
  if (req.method === 'GET' && url.pathname === '/authorize') {
    const q = url.searchParams;
    const user = q.get('user');
    if (q.get('code_challenge_method') !== 'S256' || !q.get('code_challenge') || !user || !q.get('redirect_uri')) {
      return send(res, 400, { error: 'invalid_request' });
    }
    const code = randomBytes(16).toString('hex');
    codes.set(code, [user, q.get('code_challenge')]);
    const back = new URL(q.get('redirect_uri'));
    back.searchParams.set('code', code);
    back.searchParams.set('state', q.get('state'));
    res.writeHead(302, { location: back.toString() });
    return res.end();
  }
  if (req.method === 'POST' && url.pathname === '/token') {
    const form = new URLSearchParams(await read(req));
    const entry = codes.get(form.get('code'));
    codes.delete(form.get('code'));
    const verifier = form.get('code_verifier') || '';
    const challenge = createHash('sha256').update(verifier).digest('base64url');
    if (!entry || form.get('client_secret') !== secret || entry[1] !== challenge) {
      return send(res, 400, { error: 'invalid_grant' });
    }
    return send(res, 200, { access_token: `token-${entry[0]}`, token_type: 'bearer' });
  }
  if (req.method === 'GET' && url.pathname === '/user') {
    const user = (req.headers.authorization || '').replace(/^Bearer token-/i, '');
    if (!/^[0-9]+$/.test(user)) return send(res, 401, { message: 'Bad credentials' });
    return send(res, 200, { id: Number(user), login: `load${user}`, name: `Load ${user}`, created_at: '2015-01-01T00:00:00Z' });
  }
  if (url.pathname === '/health') return send(res, 200, 'OK');
  send(res, 404, { message: 'Not Found' });
});
server.keepAliveTimeout = 60_000;
server.listen(port, '127.0.0.1', () => console.log(`oauth mock on http://127.0.0.1:${port}`));
