import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { bundleParts, sigilParts } from "./explorer-data.js";
import { witnessMatches } from "./explorer-witness.js";

const vectors = JSON.parse(readFileSync(new URL("../../../docs/spec/validator-vectors.json", import.meta.url)));
// The independent wire vectors both contain two sigils with the same public
// key. The explorer associates that key with this example wallet digest.
const nullifier = "17".repeat(32);
const mine = new Set([nullifier]);

function publication(kind) {
  const batch = kind === "batch";
  const raw = batch ? vectors.validator_sequencing.block.batch_wire : vectors.l1_sequencing.bundle.wire;
  const bytes = (start, end) => raw.slice(2 * start, 2 * end);
  const body = batch ? 44 : 128;
  const anchor = bytes(body, body + 8);
  const sigils = [body + 9, body + 121].map((start) => ({
    nullifier, anchor, pubkey: bytes(start, start + 32), commitment: bytes(start + 32, start + 64),
    nonce: bytes(start + 64, start + 96), tag: bytes(start + 96, start + 112),
  }));
  const groups = [{ anchor, count: 2, sigils }];
  const fields = batch
    ? { response: bytes(8, 40), blocks: [{ ordinal: 1, groups, root: bytes(body + 233, body + 265), signature: raw.slice(2 * (body + 265)) }] }
    : { publisher: bytes(0, 32), signature: bytes(32, 96), response: bytes(96, 128), groups };
  return { kind, ...fields, carrier: "annex", witness_index: 1, witness_hex: "5000" + raw };
}

test("the decoded wire view and highlighted annex slices agree with both protocol vectors", () => {
  for (const kind of ["bundle", "batch"]) {
    const bundle = publication(kind);
    for (const keys of [new Set(), mine]) {
      const parts = bundleParts(bundle, keys);
      assert.equal(parts.length, new Set(parts.map(p => p.key)).size);
      const projected = parts.map((part) => part.hex ?? part.text).join("");
      assert.equal(projected, bundle.witness_hex.slice(4));
    }
    const start = kind === "bundle" ? 139 : 55; // after the annex header, publication header and group header
    assert.deepEqual(witnessMatches(bundle, mine), [
      { nullifier, spans: [{ start, end: start + 112 }] },
      { nullifier, spans: [{ start: start + 112, end: start + 224 }] },
    ]);
    assert.ok(!bundle.witness_hex.includes(nullifier));
    const parts = sigilParts(nullifier, bundle);
    assert.notEqual(parts.find(p => p.key === "pubkey").hex, parts.find(p => p.key === "key").hex);
    assert.equal(parts.find(p => p.key === "tag").hex, "41".repeat(16));
  }
});

test("a record split across non-minimal pushes highlights data only and gives one searchable witness slice", () => {
  const bundle = publication("bundle");
  const raw = bundle.witness_hex.slice(4);
  const prefix = "20" + "55".repeat(32) + "ac006305676c617373"; // 42 bytes
  // The first push ends 13 bytes into the first record. A zero-byte
  // PUSHDATA1 is allowed between pushes. Use a non-minimal PUSHDATA2 next.
  bundle.carrier = "witness";
  bundle.witness_hex = prefix + "4c96" + raw.slice(0, 300) + "4c00" + "4dd300" + raw.slice(300) + "68";
  bundle.framing = [{ kind: "data", offset: 44, bytes: 150 }, { kind: "data", offset: 196, bytes: 0 }, { kind: "data", offset: 199, bytes: 211 }];
  const matches = witnessMatches(bundle, mine);
  assert.deepEqual(matches, [
    { nullifier, spans: [{ start: 181, end: 194 }, { start: 199, end: 298 }] },
    { nullifier, spans: [{ start: 298, end: 410 }] },
  ]);
  const ranges = matches[0].spans;
  const slice = ({ start, end }) => bundle.witness_hex.slice(start * 2, end * 2);
  assert.equal(ranges.map(slice).join(""), raw.slice(274, 498));
  assert.equal(slice({ start: ranges[0].start, end: ranges[1].end }), raw.slice(274, 300) + "4c004dd300" + raw.slice(300, 498));
  bundle.framing[2].offset--;
  assert.deepEqual(witnessMatches(bundle, mine), []);
});

test("unavailable or inconsistent witness data yields no offsets", () => {
  const batch = publication("batch");
  assert.deepEqual(witnessMatches(batch, new Set()), []);
  assert.deepEqual(witnessMatches({ ...batch, kind: "block" }, mine), []);
  assert.deepEqual(witnessMatches({ ...batch, witness_hex: undefined }, mine), []);
  for (const witness_index of [undefined, -1, "1", NaN]) {
    assert.deepEqual(witnessMatches({ ...batch, witness_index }, mine), []);
  }
  assert.deepEqual(witnessMatches({ ...batch, witness_hex: batch.witness_hex.slice(0, -2) }, mine), []);
  // The second record is still intact. A mismatch invalidates the mapping
  // even when the caller only wants the other one.
  batch.blocks[0].groups[0].sigils[0].tag = undefined;
  assert.deepEqual(witnessMatches(batch, mine), []);
});
