// A QR code as a PNG, from the module model alone: no canvas, so it comes
// out right where a window paints canvases wrong (Delta Chat Desktop on
// some Macs), and the same bytes everywhere. 1-bit greyscale, `scale`
// pixels a module, `quiet` modules of margin; zlib through the browser's
// CompressionStream, or stored blocks where there is none.
import "./qr-encoder.js";

export async function qrPng(text, { ecLevel = "M", scale = 8, quiet = 4 } = {}) {
  const model = qrModel(text, ecLevel, quiet);
  const n = model.O;
  const side = n * scale;
  const stride = Math.ceil(side / 8);
  const raw = new Uint8Array((stride + 1) * side);
  for (let y = 0; y < side; y++) {
    const row = y * (stride + 1);
    raw[row] = 0;
    const r = Math.floor(y / scale);
    for (let x = 0; x < side; x++) {
      // 1 is white: the light modules and the margin.
      if (!model.a(r, Math.floor(x / scale))) raw[row + 1 + (x >> 3)] |= 0x80 >> (x & 7);
    }
  }
  const idat = await zlib(raw);
  const ihdr = new Uint8Array(13);
  const v = new DataView(ihdr.buffer);
  v.setUint32(0, side);
  v.setUint32(4, side);
  ihdr[8] = 1; // bit depth
  ihdr[9] = 0; // greyscale
  const png = [new Uint8Array([137, 80, 78, 71, 13, 10, 26, 10]), chunk("IHDR", ihdr), chunk("IDAT", idat), chunk("IEND", new Uint8Array(0))];
  const out = new Uint8Array(png.reduce((n, p) => n + p.length, 0));
  let at = 0;
  for (const p of png) {
    out.set(p, at);
    at += p.length;
  }
  return out;
}

// The smallest version that holds `text` at `ecLevel`.
function qrModel(text, ecLevel, quiet) {
  for (let version = 1; version <= 40; version++) {
    try {
      return globalThis.QrCode.model(text, ecLevel, version, quiet);
    } catch {}
  }
  throw new Error("Too long for a QR code");
}

function chunk(type, data) {
  const out = new Uint8Array(12 + data.length);
  const v = new DataView(out.buffer);
  v.setUint32(0, data.length);
  for (let i = 0; i < 4; i++) out[4 + i] = type.charCodeAt(i);
  out.set(data, 8);
  v.setUint32(8 + data.length, crc32(out.subarray(4, 8 + data.length)));
  return out;
}

let table = null;
function crc32(bytes) {
  if (!table) {
    table = new Uint32Array(256);
    for (let n = 0; n < 256; n++) {
      let c = n;
      for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
      table[n] = c >>> 0;
    }
  }
  let c = 0xffffffff;
  for (const b of bytes) c = table[(c ^ b) & 0xff] ^ (c >>> 8);
  return (c ^ 0xffffffff) >>> 0;
}

async function zlib(raw) {
  if (typeof CompressionStream === "function") {
    try {
      const stream = new Blob([raw]).stream().pipeThrough(new CompressionStream("deflate"));
      return new Uint8Array(await new Response(stream).arrayBuffer());
    } catch {}
  }
  // Stored blocks: a zlib header, blocks of at most 65535 bytes, Adler-32.
  const blocks = Math.ceil(raw.length / 65535) || 1;
  const out = new Uint8Array(2 + raw.length + blocks * 5 + 4);
  out[0] = 0x78;
  out[1] = 0x01;
  let at = 2;
  for (let i = 0; i < blocks; i++) {
    const part = raw.subarray(i * 65535, Math.min(raw.length, (i + 1) * 65535));
    out[at++] = i === blocks - 1 ? 1 : 0;
    out[at++] = part.length & 0xff;
    out[at++] = part.length >> 8;
    out[at++] = ~part.length & 0xff;
    out[at++] = (~part.length >> 8) & 0xff;
    out.set(part, at);
    at += part.length;
  }
  let a = 1;
  let b = 0;
  for (const x of raw) {
    a = (a + x) % 65521;
    b = (b + a) % 65521;
  }
  new DataView(out.buffer).setUint32(at, ((b << 16) | a) >>> 0);
  return out;
}
