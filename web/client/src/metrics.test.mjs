import assert from "node:assert/strict";
import test from "node:test";

const values = new Map();
globalThis.localStorage = { getItem: key => values.get(key) ?? null, setItem: (key, value) => values.set(key, String(value)), removeItem: key => values.delete(key) };
// metrics.js reads the network description from the page as it loads.
globalThis.document = { getElementById: () => ({ textContent: JSON.stringify({ metrics: "https://wallet.example/metrics" }) }) };
const { milestone } = await import("./metrics.js");

const settled = () => new Promise(resolve => setImmediate(resolve));

// A browser with no flags, whose posts `answer` answers: the URLs posted.
function browser(answer) {
  values.clear();
  const posts = [];
  globalThis.fetch = async (url, { method }) => { posts.push(`${method} ${url}`); return answer(); };
  return posts;
}

test("metrics: a milestone refused with 429 is sent the next time it is reached", async () => {
  let status = 429;
  const posts = browser(() => ({ status }));
  milestone("first_coin_received");
  milestone("first_coin_received");
  assert.equal(posts.length, 1, "none is sent while the first is under way");
  await settled();
  status = 204;
  milestone("first_coin_received");
  await settled();
  milestone("first_coin_received");
  await settled();
  assert.deepEqual(posts, Array(2).fill("POST https://wallet.example/metrics/first_coin_received"));
});

test("metrics: any other outcome is not retried", async () => {
  for (const answer of [() => ({ status: 204 }), () => ({ status: 404 }), () => ({ status: 503 }), () => { throw new TypeError("network"); }]) {
    const posts = browser(answer);
    milestone("wallet_created");
    await settled();
    milestone("wallet_created");
    await settled();
    assert.equal(posts.length, 1);
  }
});

test("metrics: storage that fails as the flag is removed is ignored", async () => {
  const posts = browser(() => ({ status: 429 }));
  const { removeItem } = localStorage;
  localStorage.removeItem = () => { throw new Error("blocked"); };
  milestone("wallet_created");
  await settled();
  localStorage.removeItem = removeItem;
  assert.equal(posts.length, 1);
});
