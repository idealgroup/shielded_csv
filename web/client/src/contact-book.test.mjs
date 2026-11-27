import assert from "node:assert/strict";
import test from "node:test";
import { contactAddresses } from "./contact-book.js";

const alice = { id: 1, name: "Alice", card: "alice-card", requests: [{ request: "asked-alice", hash: "h" }] };
const bob = { id: 2, name: "Bob", card: "bob-card", requests: [] };
const parse = async (text) => {
  if (text === "unreadable") throw new Error("malformed payment request");
  return { address: `address-of-${text}`, mailbox: `mailbox-of-${text}` };
};

test("the addresses named by contact are only the requests this wallet sent", async () => {
  const known = await contactAddresses([alice, bob], parse);
  assert.equal(JSON.stringify(known), JSON.stringify({ "address-of-asked-alice": 1 }));
});

test("a request one parser read is read afresh by another", async () => {
  const dora = { id: 4, name: "Dora", card: "dora-card", requests: [{ request: "asked-dora", hash: "d" }] };
  // A parser that names no address, as another wallet's or a test's might.
  assert.deepEqual(await contactAddresses([dora], async () => ({ mailbox: "m" })), {});
  assert.deepEqual(await contactAddresses([dora], parse), { "address-of-asked-dora": 4 });
});
