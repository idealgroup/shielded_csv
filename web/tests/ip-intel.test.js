import assert from "node:assert/strict";
import test from "node:test";
import { compile, intelLookup, parseAddress } from "../ip-intel.js";

// iptoasn's layout: start, end, AS number, country, name.
const TABLE = [
  "5.9.0.0\t5.9.255.255\t24940\tDE\tHETZNER-AS",
  "84.128.0.0\t84.191.255.255\t3320\tDE\tDTAG",
  "171.25.192.0\t171.25.193.255\t198093\tDE\tFOUNDATION-FOR-APPLIED-PRIVACY",
  "185.0.0.0\t185.0.0.255\t0\tNone\tNot routed",
  "2a01:4f8::\t2a01:4f8:ffff:ffff:ffff:ffff:ffff:ffff\t24940\tDE\tHETZNER-AS",
  "2003::\t2003:ff:ffff:ffff:ffff:ffff:ffff:ffff\t3320\tDE\tDTAG",
].join("\n");

test("hosting providers are flagged whole and by operator, VPN and Tor ranges where they fall", () => {
  const text = compile({
    asnTable: TABLE,
    hostingAsns: new Set([24940]),
    // A Tor exit, VPN ranges overlapping and touching, and one in no
    // operator's range.
    flagged: ["171.25.193.25", "84.130.0.0/24", "84.130.1.0/24", "84.130.0.128/25", "185.0.0.7", "not an address"],
  });
  // The residential operator is kept only because a VPN range falls in it,
  // the touching VPN ranges are one, and the unrouted range is dropped.
  assert.equal(text.split("\n").filter(line => line.startsWith("a ")).length, 4);
  assert.equal(text.split("\n").filter(line => line.startsWith("f ")).length, 3);
  const look = intelLookup(text);
  assert.deepEqual(look("5.9.12.34"), { flagged: true, asn: 24940 });
  assert.deepEqual(look("::ffff:5.9.12.34"), { flagged: true, asn: 24940 });
  assert.deepEqual(look("2a01:4f8:1:2::3"), { flagged: true, asn: 24940 });
  assert.deepEqual(look("171.25.193.25"), { flagged: true, asn: 198093 });
  assert.deepEqual(look("171.25.193.26"), { flagged: false, asn: 198093 });
  assert.deepEqual(look("84.130.1.200"), { flagged: true, asn: 3320 });
  assert.deepEqual(look("84.130.2.1"), { flagged: false, asn: 3320 });
  assert.deepEqual(look("185.0.0.7"), { flagged: true, asn: null });
  assert.deepEqual(look("2003::1"), { flagged: false, asn: null });
  assert.deepEqual(look("192.0.2.1"), { flagged: false, asn: null });
  assert.deepEqual(look("not an address"), { flagged: false, asn: null });
});

test("an exempt operator is never flagged, whatever the lists say", () => {
  const look = intelLookup(compile({
    asnTable: "104.28.0.0\t104.28.255.255\t13335\tUS\tCLOUDFLARENET\n5.9.0.0\t5.9.255.255\t24940\tDE\tHETZNER-AS",
    hostingAsns: new Set([13335, 24940]),
    flagged: ["104.28.0.0/16"],
    exemptAsns: new Set([13335]),
  }));
  assert.deepEqual(look("104.28.7.7"), { flagged: false, asn: 13335 });
  assert.deepEqual(look("5.9.7.7"), { flagged: true, asn: 24940 });
});

test("addresses parse by family", () => {
  assert.deepEqual(parseAddress("1.2.3.4"), { v: 4, n: 0x01020304 });
  assert.deepEqual(parseAddress("::ffff:1.2.3.4"), { v: 4, n: 0x01020304 });
  assert.deepEqual(parseAddress("::1"), { v: 6, n: 1n });
  assert.deepEqual(parseAddress("2001:db8::1%eth0"), { v: 6, n: (0x20010db8n << 96n) | 1n });
  assert.equal(parseAddress("example.org"), null);
});
