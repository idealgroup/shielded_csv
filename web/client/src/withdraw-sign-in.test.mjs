import assert from "node:assert/strict";
import test from "node:test";

import { createWithdrawalTokens } from "./withdraw.js";
import {
  WITHDRAW_SIGN_IN_KEY, WITHDRAW_SIGN_IN_MS, accountRefusal, accountUsedUp, beginWithdrawSignIn, forgetWithdrawSignIn, needsPost, offeredProviders,
  outcomeMessage, readWithdrawReturn, signedInBack, lightningOnly, usedUpMessage, withdrawReturn,
} from "./withdraw-sign-in.js";

function memory() {
  const map = new Map();
  return {
    getItem: (k) => map.get(k) ?? null, setItem: (k, v) => { map.set(k, String(v)); }, removeItem: (k) => { map.delete(k); },
    key: (i) => [...map.keys()][i] ?? null, get length() { return map.size; },
  };
}
const gate = { issuer: "https://bridge.example", epoch: "one", key: "k", tokens: 1, require: ["@ShieldedCSV"], signin: { issuer: "https://faucet.example", post: true } };
const POST = "https://x.com/alice/status/1";
const PASS = "ab".repeat(200);
const view = { identity: "me", instance: "copy-1", generation: 1 };
const mine = (v) => v.identity === "me" && v.instance === "copy-1";
const URL_X = "https://faucet.example/withdraw/login/x?code=shielded-0123456789ab";

test("a sign-in's return is read from the fragment, and one that does not read is a failure", () => {
  assert.equal(withdrawReturn(""), null);
  assert.equal(withdrawReturn("#names=signed_in"), null);
  assert.deepEqual(withdrawReturn(`#withdraw=pass&provider=github&pass=${PASS}`), { outcome: "pass", provider: "github", pass: PASS, at: null });
  assert.deepEqual(withdrawReturn("#withdraw=wait&provider=x&at=1766600000"), { outcome: "wait", provider: "x", pass: null, at: 1766600000 });
  for (const outcome of ["young", "inactive", "unknown", "denied", "failed", "expired"]) {
    assert.deepEqual(withdrawReturn(`#withdraw=${outcome}&provider=github`), { outcome, provider: "github", pass: null, at: null });
  }
  assert.deepEqual(withdrawReturn("#withdraw=expired"), { outcome: "expired", provider: null, pass: null, at: null });
  for (const bad of ["pass&provider=x&pass=zz", `pass&pass=${PASS}`, "pass&provider=x", `pass&provider=x&pass=${"ab".repeat(5000)}`, "wait&provider=x", "wait&provider=x&at=soon", "wait&at=99999999999999", "other", ""]) {
    const read = withdrawReturn(`#withdraw=${bad}`);
    assert.equal(read.outcome, "failed", bad);
    assert.equal(read.pass, null, bad);
  }
  assert.equal(withdrawReturn("#withdraw=denied&provider=constructor").provider, null);
});

test("with X the post comes first, and is kept before the page leaves", async () => {
  const session = memory(), local = memory(), did = [];
  const begin = (provider, post) => beginWithdrawSignIn({
    gate, provider, post, view, session, local, now: 1000,
    url: async () => { did.push("url"); return URL_X; },
    keep: async (kept) => { did.push(`keep ${kept}`); },
    go: (url) => { did.push(`go ${url} ${session.getItem(WITHDRAW_SIGN_IN_KEY) !== null}`); },
  });
  await assert.rejects(begin("x", ""), /post on X first/);
  await assert.rejects(begin("x", "https://example.com/a/status/1"), /post on X first/);
  assert.deepEqual(did, [], "nothing is asked, kept or opened without the post");
  await begin("x", ` ${POST} `);
  assert.deepEqual(did, ["url", `keep ${POST}`, `go ${URL_X} true`]);
  const back = readWithdrawReturn({ hash: `#withdraw=pass&provider=x&pass=${PASS}`, session, local, now: 2000 });
  assert.deepEqual(signedInBack(back, mine), { provider: "x", pass: PASS, post: POST, payment: null, auto: true, message: "" });
  // GitHub makes no post, nor does X where the gate wants none.
  did.length = 0;
  await begin("github", "");
  assert.deepEqual(did, ["url", `go ${URL_X} true`]);
  assert.equal(needsPost({ ...gate, signin: { ...gate.signin, post: false } }, "x"), false);
  assert.equal(needsPost({ ...gate, signin: undefined }, "x"), true);
});

test("an address that is no web page is not opened", async () => {
  for (const url of ["javascript:alert(1)", undefined]) {
    await assert.rejects(beginWithdrawSignIn({ gate, provider: "github", view, session: memory(), local: memory(), url: async () => url, go: () => assert.fail("not opened") }), /no usable sign-in address/);
  }
});

const begun = async (over = {}) => {
  const session = memory(), local = memory();
  await beginWithdrawSignIn({ gate, provider: "github", view, payment: 7n, session, local, now: 1000, url: async () => URL_X, go() {}, ...over });
  return { session, local };
};
const hash = `#withdraw=pass&provider=github&pass=${PASS}`;

test("a pass is used without asking only in the tab and for the wallet that began it", async () => {
  const { session, local } = await begun();
  const back = readWithdrawReturn({ hash, session, local, now: 2000 });
  assert.equal(signedInBack(back, mine).auto, true);
  assert.equal(signedInBack(back, mine).payment, "7", "the waiting withdrawal it was for");
  const other = signedInBack(back, () => false);
  assert.equal(other.pass, null);
  assert.match(other.message, /started from another wallet/);
  // Another tab of this browser: held until the user says so.
  const elsewhere = signedInBack(readWithdrawReturn({ hash, session: memory(), local, now: 2000 }), mine);
  assert.deepEqual([elsewhere.pass, elsewhere.auto], [PASS, false]);
  // Begun nowhere here, too long ago, or with another provider.
  for (const read of [
    { hash, session: memory(), local: memory(), now: 2000 },
    { hash, session, local, now: 1001 + WITHDRAW_SIGN_IN_MS },
    { hash: hash.replace("github", "x"), session, local, now: 2000 },
  ]) {
    const back = signedInBack(readWithdrawReturn(read), mine);
    assert.equal(back.pass, null);
    assert.match(back.message, /not started from this wallet/);
  }
});

test("the marks outlast a load that has to load again, and no pass is kept in them", async () => {
  const { session, local } = await begun();
  for (let i = 0; i < 2; i++) assert.equal(readWithdrawReturn({ hash, session, local, now: 2000 }).here, true);
  for (const storage of [session, local]) assert.ok(!storage.getItem(WITHDRAW_SIGN_IN_KEY).includes(PASS));
  forgetWithdrawSignIn({ session, local });
  assert.equal(session.length + local.length, 0);
  // A load that is no return gives this tab's sign-in up; another tab's
  // may still come back.
  const again = await begun();
  assert.equal(readWithdrawReturn({ hash: "", ...again, now: 2000 }), null);
  assert.equal(again.session.length, 0);
  assert.equal(again.local.length, 1);
});

test("each outcome says what happened, a wait with its time", () => {
  const said = (outcome, provider = "x", at) => outcomeMessage({ outcome, provider, at }, (t) => `<${t}>`);
  assert.equal(said("wait", "x", 123), "You can withdraw from <123>. Sign in again with the same X account then.");
  assert.match(outcomeMessage({ outcome: "wait", provider: "x", at: 1766600000 }), /202[45]/, "a local date by default");
  assert.match(said("young"), /X account was made too recently/);
  assert.match(said("inactive", "github"), /GitHub account does not have enough activity/);
  assert.match(said("unknown", "github"), /did not take part in the earlier faucet campaign/);
  assert.match(said("denied"), /^X did not sign you in/);
  assert.match(said("failed", null), /did not go through/);
  assert.match(said("expired", null), /expired or was used already/);
});

test("the bridge's refusals are told by its word, and say whether the pass is still good", () => {
  const said = (word) => accountRefusal({ accountRefusal: word, message: "prose" });
  assert.match(said("account_held").message, /held for review. Try again later/);
  assert.equal(said("account_held").over, false, "signing in again later is offered");
  assert.equal(said("account_rejected").over, true);
  assert.match(said("author_mismatch").message, /not by the X account you signed in with/);
  assert.equal(said("author_mismatch").keep, true);
  for (const word of ["pass_expired", "pass_invalid", "pass_malformed", "pass_required"]) assert.match(said(word).message, /[Ss]ign in/);
  assert.equal(accountRefusal(new Error("account_held: x")), null, "never read from prose");
});

test("once an account's one token is used, that is said instead of offering another post", () => {
  const tokens = createWithdrawalTokens({ storage: memory() });
  assert.equal(accountUsedUp(tokens, "me", gate), false);
  // The post kept while away at the sign-in is no batch, and is found again.
  tokens.save("me", gate, POST, []);
  assert.equal(tokens.post("me", gate), POST);
  assert.equal(accountUsedUp(tokens, "me", gate), false);
  tokens.save("me", gate, POST, ["t0"]);
  assert.equal(accountUsedUp(tokens, "me", gate), false);
  assert.equal(tokens.take("me", gate), "t0");
  assert.equal(accountUsedUp(tokens, "me", gate), true);
  // Restored elsewhere and signed in again: the same token, still used here.
  tokens.save("me", gate, POST, ["t0"]);
  assert.equal(accountUsedUp(tokens, "me", gate), true);
  assert.equal(usedUpMessage(gate), "This account has made its withdrawal");
  assert.equal(usedUpMessage({ ...gate, tokens: 3 }), "This account's withdrawals are used up");
  // Its Lightning payment came back: only a Bitcoin withdrawal has none.
  tokens.returned("me", gate, "t0", tokens.use("me", gate, "t0"));
  assert.equal(accountUsedUp(tokens, "me", gate, { lightning: true }), false);
  assert.equal(accountUsedUp(tokens, "me", gate), true);
  assert.equal(lightningOnly(tokens, "me", gate), true);
  assert.equal(usedUpMessage(gate, true), "This withdrawal can now be made only over Lightning");
  assert.equal(tokens.take("me", gate, { lightning: true }), "t0");
  assert.equal(lightningOnly(tokens, "me", gate), false);
  const plain = { ...gate, signin: undefined };
  assert.equal(accountUsedUp(tokens, "me", plain), false, "a gate without sign-in offers the post as before");
  assert.equal(usedUpMessage(plain), "This post's withdrawals are used up");
});

test("the accounts offered are the service's, and X alone when it does not say", async () => {
  const answering = (body, ok = true) => async (url) => { assert.equal(url, "https://faucet.example/status"); return { ok, json: async () => body }; };
  const asked = (fetch) => offeredProviders("https://faucet.example/", { fetch });
  assert.deepEqual(await asked(answering({ withdrawals: { providers: ["github", "x", "myspace"], wait_days: 7 } })), { providers: ["github", "x"], waitDays: 7 });
  const x = { providers: ["x"], waitDays: 0 };
  assert.deepEqual(await asked(answering({})), x);
  assert.deepEqual(await asked(answering({ withdrawals: { providers: ["github"] } }, false)), x);
  assert.deepEqual(await asked(async () => { throw new Error("offline"); }), x);
});
