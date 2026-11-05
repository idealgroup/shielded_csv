// The sync formats alone (client/src/wallet-sync.js): sealing, which claim
// holds the wallet, which copy is the newest, push names.
import assert from "node:assert/strict";
import { test } from "node:test";
import { claimId, displacedBy, latestState, openSync, pushDigest, sealSync, syncKey, winnerOf } from "../client/src/wallet-sync.js";

const WORDS = "abandon ability able about above absent absorb abstract absurd abuse access accident";

test("a copy opens with the same words, whatever their spacing and case, and not with others", async () => {
  const entry = { t: "snap", v: 1, dev: "a", claim: "1:a", seq: 1, keyfile: "ab".repeat(2000), local: { x: "y" } };
  const sealed = await sealSync(await syncKey(WORDS), entry);
  assert.equal(sealed.v, 1);
  assert.ok(sealed.box.length < 2000, "a mostly-hex copy is compressed");
  assert.deepEqual(await openSync(await syncKey(`  ${WORDS.toUpperCase().replace(/ /g, "   ")} `), sealed), entry);
  const other = WORDS.replace("abandon", "zoo");
  await assert.rejects(openSync(await syncKey(other), sealed));
  await assert.rejects(syncKey("  "));
});

test("the latest claim holds the wallet, ties going to the higher device id", () => {
  const a = { t: "claim", dev: "a", at: 10 };
  const b = { t: "claim", dev: "b", at: 10 };
  const c = { t: "claim", dev: "c", at: 9 };
  assert.equal(winnerOf([a, c, b]), b);
  assert.equal(claimId(b), "10:b");
  assert.equal(winnerOf([]), null);
});

test("the newest copy is the holder's own, or the handover to it, never a fork from an older claim", () => {
  const claimA = { t: "claim", dev: "a", at: 1 };
  const claimB = { t: "claim", dev: "b", at: 2 };
  const snap = (dev, claim, seq, extra = {}) => ({ t: "snap", dev, claim, seq, keyfile: "00", ...extra });
  const a1 = snap("a", "1:a", 1);
  const a2 = snap("a", "1:a", 2);
  // B claimed; A, not yet aware, wrote on past it: a fork, passed over.
  const aFork = snap("a", "1:a", 5);
  assert.equal(latestState([claimA, a1, a2, claimB]), a2, "B has written nothing: the last copy under A");
  const handover = snap("a", "1:a", 3, { handover: "2:b" });
  assert.equal(latestState([claimA, a1, a2, claimB, handover]), handover, "A's last state for B");
  const b4 = snap("b", "2:b", 4);
  assert.equal(latestState([claimA, a1, a2, claimB, handover, b4, aFork]), b4);
  // B wrote at the same seq as a late handover: B's own wins.
  const b3 = snap("b", "2:b", 3);
  assert.equal(latestState([claimA, a2, claimB, b3, handover]), b3);
  // No claims at all: the highest seq.
  assert.equal(latestState([a1, a2]), a2);
});

test("a push is named by its content", () => {
  const push = { kind: "proof", from_key: "ab", box: "xyz", from: "bob@x", name: "Bob" };
  assert.equal(pushDigest(push), pushDigest(JSON.parse(JSON.stringify(push))));
  assert.notEqual(pushDigest(push), pushDigest({ ...push, box: "xyw" }));
});

test("a Telegram wallet steps aside when deleted elsewhere or when another wallet claimed the account after it", async () => {
  const mine = (t, at) => ({ entry: { t, dev: "a", at }, kind: t });
  const theirs = (kind) => ({ entry: null, kind });
  assert.equal(displacedBy([]), null);
  assert.equal(displacedBy([mine("claim", 1), mine("snap", 2)]), null);
  // Deleted on another device: its marker, and no claim of its own after it.
  assert.equal(displacedBy([mine("claim", 1), mine("gone", 5)]), "deleted");
  assert.equal(displacedBy([mine("gone", 5), theirs("claim"), theirs("snap")]), "deleted");
  // The same words restored afterwards claim past the marker.
  assert.equal(displacedBy([mine("gone", 5), mine("claim", 6)]), null);
  // Another wallet claimed the account after this one; another's marker or
  // snapshot alone does not count.
  assert.equal(displacedBy([mine("claim", 1), theirs("claim"), theirs("snap")]), "other");
  assert.equal(displacedBy([theirs("claim"), mine("claim", 9)]), null);
  assert.equal(displacedBy([theirs("gone"), mine("claim", 1)]), null);
  assert.equal(displacedBy([mine("claim", 1), theirs("snap")]), null);
});

test("a gone marker opens like any entry", async () => {
  const key = await syncKey(WORDS);
  const gone = { t: "gone", v: 1, dev: "a", at: 7 };
  assert.deepEqual(await openSync(key, await sealSync(key, gone)), gone);
});
