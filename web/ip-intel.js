// Which client addresses belong to a hosting provider, a VPN or a Tor exit,
// and which network operator (AS number) holds them, for the admission
// handler (create-handler.js): such an address is never let in free and also
// counts under its operator, so a farm of servers at one provider shares one
// count. The facts come from a file `ip-intel-update.mjs` compiles from free
// lists; without it every address is ordinary.
import fs from "node:fs";
import net from "node:net";

// An address as { v: 4 | 6, n }, n a number for IPv4 (IPv4 mapped into IPv6
// included) and a BigInt for IPv6; null for anything else.
export function parseAddress(address) {
  const mapped = address.match(/^::ffff:(\d+\.\d+\.\d+\.\d+)$/i);
  const ipv4 = mapped ? mapped[1] : address;
  if (net.isIPv4(ipv4)) return { v: 4, n: ipv4.split(".").reduce((n, octet) => n * 256 + Number(octet), 0) };
  if (!net.isIPv6(address)) return null;
  const [head, tail] = address.split("%")[0].split("::");
  const groups = (part) =>
    part
      ? part.split(":").flatMap((g) => {
          if (!g.includes(".")) return [parseInt(g, 16)];
          const [a, b, c, d] = g.split(".").map(Number);
          return [(a << 8) | b, (c << 8) | d];
        })
      : [];
  const left = groups(head);
  const right = tail === undefined ? [] : groups(tail);
  const all = [...left, ...Array(Math.max(0, 8 - left.length - right.length)).fill(0), ...right];
  return { v: 6, n: all.reduce((n, g) => (n << 16n) | BigInt(g), 0n) };
}

// The range a CIDR, or a single address, covers: { v, start, end }.
function cidrRange(text) {
  const [address, bits] = text.split("/");
  const parsed = parseAddress(address);
  if (!parsed) return null;
  const width = parsed.v === 4 ? 32 : 128;
  const prefix = bits === undefined ? width : Number(bits);
  if (!(prefix >= 0 && prefix <= width)) return null;
  if (parsed.v === 4) {
    const size = 2 ** (32 - prefix);
    const start = Math.floor(parsed.n / size) * size;
    return { v: 4, start, end: start + size - 1 };
  }
  const host = (1n << BigInt(128 - prefix)) - 1n;
  return { v: 6, start: parsed.n & ~host, end: parsed.n | host };
}

// Ranges sorted by start, overlapping or touching ones merged.
function merge(ranges) {
  const sorted = [...ranges].sort((a, b) => (a.start < b.start ? -1 : a.start > b.start ? 1 : 0));
  const out = [];
  for (const range of sorted) {
    const last = out.at(-1);
    if (last && range.start <= last.end + (typeof last.end === "bigint" ? 1n : 1)) {
      if (range.end > last.end) last.end = range.end;
    } else out.push({ ...range });
  }
  return out;
}

// The last of `sorted` (by start) whose start is at most `n`, or null.
function floor(sorted, n) {
  let lo = 0;
  let hi = sorted.length - 1;
  let found = null;
  while (lo <= hi) {
    const mid = (lo + hi) >> 1;
    if (sorted[mid].start <= n) {
      found = sorted[mid];
      lo = mid + 1;
    } else hi = mid - 1;
  }
  return found;
}

const write = (v, n) => (v === 4 ? String(n) : n.toString(16));
const read = (v, text) => (v === 4 ? Number(text) : BigInt(`0x${text}`));

// The intelligence file from its sources: `asnTable`, iptoasn's
// tab-separated ranges (start, end, AS number, ...), `hostingAsns`, the AS
// numbers of hosting and VPN providers, `flagged`, VPN ranges and Tor exits
// (CIDRs or addresses), and `exemptAsns`, operators never flagged whatever
// the lists say (the relays that carry many ordinary users, such as iCloud
// Private Relay). It keeps the operator ranges of hosting providers whole
// (`a 4|6 start end asn 1`), the others' only where a flagged address falls
// (`a … 0`, or `a … x` for an exempt operator), and the flagged ranges
// (`f 4|6 start end`).
export function compile({ asnTable, hostingAsns, flagged, exemptAsns = new Set() }) {
  const ranges = flagged.map(cidrRange).filter(Boolean);
  const byFamily = { 4: merge(ranges.filter((r) => r.v === 4)), 6: merge(ranges.filter((r) => r.v === 6)) };
  const flags = [...byFamily[4], ...byFamily[6]];
  const lines = [];
  for (const line of asnTable.split("\n")) {
    const [startText, endText, asnText] = line.split("\t");
    const start = startText && parseAddress(startText);
    const end = endText && parseAddress(endText);
    const asn = Number(asnText);
    if (!start || !end || start.v !== end.v || !asn) continue;
    const exempt = exemptAsns.has(asn);
    const hosting = !exempt && hostingAsns.has(asn);
    // A flagged range overlaps this one when the last starting at or before
    // its end ends at or after its start.
    const near = floor(byFamily[start.v], end.n);
    if (hosting || (near && near.end >= start.n)) {
      lines.push(`a ${start.v} ${write(start.v, start.n)} ${write(end.v, end.n)} ${asn} ${exempt ? "x" : hosting ? 1 : 0}`);
    }
  }
  for (const range of flags) lines.push(`f ${range.v} ${write(range.v, range.start)} ${write(range.v, range.end)}`);
  return `${lines.join("\n")}\n`;
}

// A lookup over an intelligence file's text: `address` →
// { flagged, asn }, asn null where the file has no operator for it.
export function intelLookup(text) {
  const operators = { 4: [], 6: [] };
  const flags = { 4: [], 6: [] };
  for (const line of text.split("\n")) {
    const [kind, family, startText, endText, asn, hosting] = line.split(" ");
    const v = Number(family);
    if ((kind !== "a" && kind !== "f") || (v !== 4 && v !== 6)) continue;
    const range = { start: read(v, startText), end: read(v, endText) };
    if (kind === "a") operators[v].push({ ...range, asn: Number(asn), hosting: hosting === "1", exempt: hosting === "x" });
    else flags[v].push(range);
  }
  for (const list of [...Object.values(operators), ...Object.values(flags)]) {
    list.sort((a, b) => (a.start < b.start ? -1 : a.start > b.start ? 1 : 0));
  }
  return (address) => {
    const parsed = parseAddress(address);
    if (!parsed) return { flagged: false, asn: null };
    const operator = floor(operators[parsed.v], parsed.n);
    const held = operator && operator.end >= parsed.n ? operator : null;
    const flag = floor(flags[parsed.v], parsed.n);
    return {
      flagged: !held?.exempt && Boolean(held?.hosting || (flag && flag.end >= parsed.n)),
      asn: held ? held.asn : null,
    };
  };
}

// A lookup over the file at `path`, read again when it changes (looked at
// no more than once a minute). A missing or unreadable file looks up
// nothing, until it appears.
export function watchIntel(path) {
  let lookup = () => ({ flagged: false, asn: null });
  let seen = 0;
  let checked = -Infinity;
  return (address) => {
    const now = Date.now();
    if (now - checked > 60_000) {
      checked = now;
      try {
        const { mtimeMs } = fs.statSync(path);
        if (mtimeMs !== seen) {
          lookup = intelLookup(fs.readFileSync(path, "utf8"));
          seen = mtimeMs;
        }
      } catch {}
    }
    return lookup(address);
  };
}
