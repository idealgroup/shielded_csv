import assert from "node:assert/strict";
import test from "node:test";
import { contactAddresses, contactOfRequest } from "./contact-book.js";

const alice = { id: 1, name: "Alice", card: "alice-card", requests: [{ request: "asked-alice", hash: "h" }] };
const bob = { id: 2, name: "Bob", card: "bob-card", requests: [] };
const parse = async (text) => {
  if (text === "unreadable") throw new Error("malformed payment request");
  return { address: `address-of-${text}` };
};

test("a contact's addresses are its card, the requests sent it and the requests it sent", async () => {
  const known = await contactAddresses([alice, bob], [
    { request: "from-bob", from: 2 },
    { request: "unreadable", from: 1 },
  ], parse);
  assert.equal(JSON.stringify(known), JSON.stringify({
    "address-of-alice-card": 1, "address-of-asked-alice": 1, "address-of-bob-card": 2, "address-of-from-bob": 2,
  }));
});

test("only a contact's card or a request it sent says who a payee is", () => {
  const requested = [{ request: "from-bob", from: 2 }, { request: "from-gone", from: 9 }];
  assert.equal(contactOfRequest([alice, bob], requested, "alice-card"), alice);
  assert.equal(contactOfRequest([alice, bob], requested, "from-bob"), bob);
  assert.equal(contactOfRequest([alice, bob], requested, "from-gone"), null, "a contact that is gone names nobody");
  assert.equal(contactOfRequest([alice, bob], requested, "pays-alices-address"), null, "anyone can post a request that pays a contact's address");
});
