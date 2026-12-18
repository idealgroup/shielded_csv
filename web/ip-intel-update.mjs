// Compiles the address intelligence the admission handler reads
// (ip-intel.js, IP_INTEL_FILE) from free lists, and writes it to the path
// given: node ip-intel-update.mjs /var/lib/shieldedcsv/app/ip-intel.txt
// Run daily (deploy/shieldedcsv-ip-intel.timer). Sources:
// - iptoasn.com's address ranges by AS number (PDDL);
// - X4BNet/lists_vpn's AS numbers of hosting and VPN providers and its VPN
//   ranges (MIT);
// - the Tor Project's list of exit addresses.
// A source that fails, or lists that do not look like the last ones, leave
// the file as it was: a bad list would make ordinary users pay for welcomes.
import fs from "node:fs";
import zlib from "node:zlib";
import { compile } from "./ip-intel.js";

const SOURCES = {
  asnTable: "https://iptoasn.com/data/ip2asn-combined.tsv.gz",
  hosting: "https://raw.githubusercontent.com/X4BNet/lists_vpn/main/input/datacenter/ASN.txt",
  vpnAsns: "https://raw.githubusercontent.com/X4BNet/lists_vpn/main/input/vpn/ASN.txt",
  vpn4: "https://raw.githubusercontent.com/X4BNet/lists_vpn/main/output/vpn/ipv4.txt",
  vpn6: "https://raw.githubusercontent.com/X4BNet/lists_vpn/main/output/vpn/ipv6.txt",
  tor: "https://check.torproject.org/torbulkexitlist",
};
// Relays that carry many ordinary users, never flagged: Cloudflare (WARP,
// iCloud Private Relay), Akamai's Private Relay egress and Akamai, Fastly.
const EXEMPT = new Set([13335, 36183, 20940, 54113]);
// Home broadband operators no list of hosting providers should name.
const RESIDENTIAL = [3320, 7922, 3215, 2856, 701, 7018, 3209, 6830, 1221, 4134];
// What the lists are allowed to come to: X4BNet names about a thousand
// hosting operators and about 3.3 million IPv4 addresses of VPNs.
const HOSTING_RANGE = [300, 5_000];
const MAX_VPN_V4 = 20_000_000;

const out = process.argv[2];
if (!out) throw new Error("usage: node ip-intel-update.mjs <output file>");
// Three tries for each source, five seconds apart: a connection reset now
// and then is no reason to keep yesterday's lists.
const get = async (url) => {
  for (let tries = 1; ; tries++) {
    try {
      const res = await fetch(url, { signal: AbortSignal.timeout(120_000) });
      if (!res.ok) throw new Error(`${url}: ${res.status}`);
      return Buffer.from(await res.arrayBuffer());
    } catch (e) {
      if (tries === 3) throw e;
      await new Promise((resolve) => setTimeout(resolve, 5_000));
    }
  }
};
const [asnTable, hosting, vpnAsns, vpn4, vpn6, tor] = await Promise.all(Object.values(SOURCES).map(get));
// "AS1234 # name" lines.
const asns = (text) => new Set([...text.toString().matchAll(/^AS(\d+)/gm)].map((m) => Number(m[1])));
const lines = (text) => text.toString().split("\n").map((line) => line.trim()).filter((line) => line && !line.startsWith("#"));
const hostingAsns = new Set([...asns(hosting), ...asns(vpnAsns)]);
const vpnV4 = lines(vpn4).reduce((sum, cidr) => sum + (cidr.includes(":") ? 0 : 2 ** (32 - Number(cidr.split("/")[1] ?? 32))), 0);
const refuse = (why) => {
  console.error(`${out} left as it was: ${why}`);
  process.exit(1);
};
if (hostingAsns.size < HOSTING_RANGE[0] || hostingAsns.size > HOSTING_RANGE[1]) refuse(`${hostingAsns.size} hosting operators`);
const home = RESIDENTIAL.filter((asn) => hostingAsns.has(asn));
if (home.length) refuse(`home broadband operators listed as hosting: AS${home.join(", AS")}`);
if (vpnV4 > MAX_VPN_V4) refuse(`${vpnV4} IPv4 addresses of VPNs`);
const compiled = compile({
  asnTable: zlib.gunzipSync(asnTable).toString(),
  hostingAsns,
  flagged: [...lines(vpn4), ...lines(vpn6), ...lines(tor)],
  exemptAsns: EXEMPT,
});
const count = compiled.split("\n").length - 1;
// Next to the last file, no more than twice or less than half as many. Lists
// that rightly changed more than that are taken once the file is deleted.
try {
  const last = fs.readFileSync(out, "utf8").split("\n").length - 1;
  if (count > 2 * last || count < last / 2) refuse(`${count} ranges where the last file had ${last}`);
} catch (e) {
  if (e.code !== "ENOENT") throw e;
}
fs.writeFileSync(`${out}.tmp`, compiled);
fs.renameSync(`${out}.tmp`, out);
console.log(`${out}: ${count} ranges`);
