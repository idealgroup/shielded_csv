// bech32m (BIP 350) and the payment request TLV stream
// (crates/wallet/src/request.rs): types 0 version (u8 0), 2 address (32
// bytes), 3 courier, 5 amount (u64 big-endian), 7 memo, 9 reply, 11 chat
// (the payee's Delta Chat address, for a bridge to relay the proof to),
// strictly increasing, at most once each; type and length are BigSize. The
// mini-app uses `withTerms` to put an amount and message on a request the
// bot issued ahead without a round trip, the bridge variant `withChat` to
// name its owner on every request; the dev shim's fake bot uses the rest.

const CHARSET = "qpzry9x8gf2tvdw0s3jn54khce6mua7l";
const GEN = [0x3b6a57b2, 0x26508e6d, 0x1ea119fa, 0x3d4233dd, 0x2a1462b3];
const BECH32M = 0x2bc830a3;

function polymod(values) {
  let chk = 1;
  for (const v of values) {
    const top = chk >>> 25;
    chk = ((chk & 0x1ffffff) << 5) ^ v;
    for (let i = 0; i < 5; i++) if ((top >>> i) & 1) chk ^= GEN[i];
  }
  return chk >>> 0;
}

function hrpExpand(hrp) {
  return [...[...hrp].map((c) => c.charCodeAt(0) >>> 5), 0, ...[...hrp].map((c) => c.charCodeAt(0) & 31)];
}

function convertBits(data, from, to, pad) {
  let acc = 0;
  let bits = 0;
  const out = [];
  const max = (1 << to) - 1;
  for (const v of data) {
    acc = (acc << from) | v;
    bits += from;
    while (bits >= to) {
      bits -= to;
      out.push((acc >>> bits) & max);
    }
  }
  if (pad) {
    if (bits) out.push((acc << (to - bits)) & max);
  } else if (bits >= from || (acc << (to - bits)) & max) {
    throw new Error("bad padding");
  }
  return out;
}

export function encode(hrp, bytes) {
  const data = convertBits(bytes, 8, 5, true);
  const values = [...hrpExpand(hrp), ...data, 0, 0, 0, 0, 0, 0];
  const mod = polymod(values) ^ BECH32M;
  const checksum = Array.from({ length: 6 }, (_, i) => (mod >>> (5 * (5 - i))) & 31);
  return `${hrp}1${[...data, ...checksum].map((d) => CHARSET[d]).join("")}`;
}

export function decode(s) {
  const lower = s.toLowerCase();
  if (lower !== s && s.toUpperCase() !== s) throw new Error("mixed case");
  const pos = lower.lastIndexOf("1");
  if (pos < 1 || pos + 7 > lower.length) throw new Error("not bech32m");
  const hrp = lower.slice(0, pos);
  const data = [...lower.slice(pos + 1)].map((c) => {
    const d = CHARSET.indexOf(c);
    if (d < 0) throw new Error("not bech32m");
    return d;
  });
  if (polymod([...hrpExpand(hrp), ...data]) !== BECH32M) throw new Error("bad checksum");
  return { hrp, bytes: Uint8Array.from(convertBits(data.slice(0, -6), 5, 8, false)) };
}

// TLV

function bigSize(n) {
  if (n < 0xfd) return [n];
  if (n < 0x10000) return [0xfd, n >>> 8, n & 0xff];
  throw new Error("too long for a request");
}

function readBigSize(bytes, at) {
  const first = bytes[at];
  if (first < 0xfd) return [first, at + 1];
  if (first === 0xfd) return [(bytes[at + 1] << 8) | bytes[at + 2], at + 3];
  throw new Error("unsupported length");
}

const encoder = new TextEncoder();
const decoder = new TextDecoder();

const REPLY_PREFIX = encoder.encode("https://i.delta.chat/#");

function startsWith(bytes, prefix) {
  return bytes.length >= prefix.length && prefix.every((b, i) => bytes[i] === b);
}

// Something before the first `@`, a `.` after it, no whitespace: as
// `is_chat_address` in the wallet's parser.
function isChatAddress(bytes) {
  let text;
  try {
    text = new TextDecoder("utf-8", { fatal: true }).decode(bytes);
  } catch {
    return false;
  }
  const at = text.indexOf("@");
  return at > 0 && text.slice(at + 1).includes(".") && !/\s/.test(text);
}

export function encodeRequest(hrp, { address, courier, amount, memo, reply, chat }) {
  const records = [[0, [0]], [2, [...address]]];
  if (courier) records.push([3, [...encoder.encode(courier)]]);
  if (amount) {
    const a = new Uint8Array(8);
    new DataView(a.buffer).setBigUint64(0, BigInt(amount));
    records.push([5, [...a]]);
  }
  if (memo) records.push([7, [...encoder.encode(memo)]]);
  if (reply) records.push([9, [...encoder.encode(reply)]]);
  if (chat) records.push([11, [...encoder.encode(chat)]]);
  const bytes = records.flatMap(([t, v]) => [...bigSize(t), ...bigSize(v.length), ...v]);
  return encode(hrp, Uint8Array.from(bytes));
}

const hex = (bytes) => [...bytes].map((b) => b.toString(16).padStart(2, "0")).join("");

// The records of a request's TLV stream, `[[type, bytes], …]`, in order.
function records(bytes) {
  const out = [];
  let at = 0;
  while (at < bytes.length) {
    let type, len;
    [type, at] = readBigSize(bytes, at);
    [len, at] = readBigSize(bytes, at);
    if (at + len > bytes.length) throw new Error("truncated record");
    out.push([type, bytes.slice(at, at + len)]);
    at += len;
  }
  return out;
}

// `request` asking `amount` (null: any amount) with `memo` (null: none)
// instead, every other record kept (address, courier, reply), in type order
// and under the same network; the same address, so a payment to it is the
// issuer's. Throws for anything not a request.
export function withTerms(request, amount, memo) {
  const amountBytes = () => {
    const a = new Uint8Array(8);
    new DataView(a.buffer).setBigUint64(0, BigInt(amount));
    return a;
  };
  return withRecords(request, { 5: amount ? amountBytes() : null, 7: memo ? encoder.encode(memo) : null });
}

// `request` naming `chat`, the payee's Delta Chat address (type 11), in
// place of any it named; the rest kept.
export function withChat(request, chat) {
  return withRecords(request, { 11: chat ? encoder.encode(chat) : null });
}

// `request` naming `reply` (type 9: the invite link of the bot or bridge
// that reaches the payee), in place of any it named; the rest kept.
export function withReply(request, reply) {
  return withRecords(request, { 9: reply ? encoder.encode(reply) : null });
}

// `request` without its signature (records 13 and 15): a preview of other
// terms is honestly unsigned rather than signed wrong.
export function unsigned(request) {
  return withRecords(request, { 13: null, 15: null });
}

// `request` with each record in `set` replaced (null: removed), the rest kept.
function withRecords(request, set) {
  const { hrp, bytes } = decode(request.trim());
  const kept = records(bytes).filter(([type]) => !(type in set));
  for (const [type, value] of Object.entries(set)) if (value) kept.push([Number(type), value]);
  kept.sort((a, b) => a[0] - b[0]);
  return encode(hrp, Uint8Array.from(kept.flatMap(([t, v]) => [...bigSize(t), ...bigSize(v.length), ...v])));
}

// `{ address (hex), courier, amount, memo, reply, chat }`, or throws.
export function parseRequest(s, hrp) {
  const trimmed = s.trim();
  if (/^[0-9a-f]{64}$/i.test(trimmed)) return { address: trimmed.toLowerCase(), courier: null, amount: null, memo: null, reply: null, chat: null };
  const { hrp: found, bytes } = decode(trimmed);
  if (found !== hrp) throw new Error(`a request for another network (${found}, not ${hrp})`);
  const out = { address: null, courier: null, amount: null, memo: null, reply: null, chat: null, key: null };
  let at = 0;
  let last = -1;
  while (at < bytes.length) {
    let type, len;
    [type, at] = readBigSize(bytes, at);
    [len, at] = readBigSize(bytes, at);
    if (type <= last) throw new Error("records out of order");
    last = type;
    const value = bytes.slice(at, at + len);
    at += len;
    if (type === 0) {
      if (len !== 1 || value[0] !== 0) throw new Error("unknown request version");
    } else if (type === 2) out.address = hex(value);
    else if (type === 3) out.courier = decoder.decode(value);
    else if (type === 5) out.amount = Number(new DataView(value.buffer, value.byteOffset).getBigUint64(0));
    else if (type === 7) out.memo = decoder.decode(value);
    // 9 and 11 are a chat wallet's reply and chat address, or a web
    // wallet contact's key and signature (crates/wallet/src/request.rs):
    // told apart by what they hold, as the wallet's own parser does.
    else if (type === 9 && startsWith(value, REPLY_PREFIX)) out.reply = decoder.decode(value);
    else if (type === 11 && isChatAddress(value)) out.chat = decoder.decode(value);
    else if (type === 13) out.key = hex(value);
    else if (type % 2 === 0) throw new Error(`unknown record ${type}`);
  }
  if (!out.address) throw new Error("not a payment request: no address");
  return out;
}
