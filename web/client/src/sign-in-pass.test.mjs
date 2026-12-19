import assert from "node:assert/strict";
import test from "node:test";
import { withSignInPass } from "./sign-in-pass.js";

const LOGIN = "https://faucet.test/faucet/login/github?tokens=blind&first=20771";
const reply = (value, status = 200) => ({ ok: status >= 200 && status < 300, status, json: async () => value });

// A faucet whose status says `required`, and a wallet server answering the
// exchange from `answers` in turn; what each was asked.
function servers(required, answers) {
  const asked = [];
  const fetch = async (url, init = {}) => {
    asked.push({ url, body: init.body ? JSON.parse(init.body) : null });
    if (url === "https://faucet.test/faucet/status") return reply(required === undefined ? {} : { sign_in_pass: required });
    assert.equal(url, "/sign-in-pass");
    assert.equal(init.method, "POST");
    assert.equal(init.headers["Content-Type"], "application/json");
    const next = answers.shift();
    if (next instanceof Error) throw next;
    return next;
  };
  return { fetch, asked };
}
const solve = async challenge => ({ challenge, solution: { counter: challenge.id } });

test("a faucet that asks for no pass is signed in to as before, with no work", async () => {
  for (const required of [false, undefined]) {
    const { fetch, asked } = servers(required, []);
    let checked = false;
    assert.equal(await withSignInPass(LOGIN, { faucet: "https://faucet.test/faucet/", solve, fetch, onChecking: () => { checked = true; } }), LOGIN);
    assert.equal(checked, false);
    assert.deepEqual(asked.map(({ url }) => url), ["https://faucet.test/faucet/status"]);
  }
});

test("a pass is asked for, every challenge solved, and added to the login", async () => {
  const { fetch, asked } = servers(true, [reply({ challenge: { id: 1 } }), reply({ challenge: { id: 2 } }), reply({ pass: "pass-AbC_123-xyz" })]);
  let checked = 0;
  const href = await withSignInPass(LOGIN, { faucet: "https://faucet.test/faucet", solve, fetch, onChecking: () => checked++ });
  assert.equal(checked, 1);
  assert.equal(new URL(href).searchParams.get("pass"), "pass-AbC_123-xyz");
  assert.equal(new URL(href).searchParams.get("tokens"), "blind");
  assert.deepEqual(asked.slice(1).map(({ body }) => body), [{}, { challenge: { id: 1 }, solution: { counter: 1 } }, { challenge: { id: 2 }, solution: { counter: 2 } }]);
});

test("a wallet server that gives no pass leaves the login as it was", async () => {
  const { fetch } = servers(true, [reply({ pass: null })]);
  assert.equal(await withSignInPass(LOGIN, { faucet: "https://faucet.test/faucet", solve, fetch }), LOGIN);
});

test("an unreachable faucet, wallet server or faucet listener stops the sign-in with a message", async () => {
  await assert.rejects(withSignInPass(LOGIN, { faucet: "https://faucet.test/faucet", solve, fetch: async () => { throw new TypeError("offline"); } }),
    /The faucet is unavailable/);
  for (const answer of [reply({ error: "unavailable" }, 503), new TypeError("offline"), reply({ pass: 7 })]) {
    const { fetch } = servers(true, [answer]);
    await assert.rejects(withSignInPass(LOGIN, { faucet: "https://faucet.test/faucet", solve, fetch }), /Try again/);
  }
  // A challenge that keeps rising is given up on rather than solved forever.
  const { fetch } = servers(true, Array.from({ length: 4 }, (_, id) => reply({ challenge: { id } })));
  await assert.rejects(withSignInPass(LOGIN, { faucet: "https://faucet.test/faucet", solve, fetch }), /Could not check this browser/);
});
