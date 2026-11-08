// The mini-app's icon: the shield the QR carries (SHIELD_ICON in
// client/src/qr-draw.js), pastel lilac on pink, drawn here as a PNG without a
// canvas: the path's curves are flattened and the shape scan-filled, with
// 4×4 samples a pixel for its edges.
import zlib from "node:zlib";

// SHIELD_ICON, "M480-80q-139-35-229.5-159.5T160-516v-244l320-120 320 120v244q0 152-90.5 276.5T480-80Z",
// in a 960 × 960 box with y counted down from the top (the viewBox is 0 -960 960 960).
function shieldOutline() {
  const points = [];
  let at = [480, 880];
  let control = null;
  const line = (p) => (points.push(p), (at = p), (control = null));
  const quad = (c, p) => {
    for (let i = 1; i <= 24; i++) {
      const t = i / 24;
      const u = 1 - t;
      points.push([u * u * at[0] + 2 * u * t * c[0] + t * t * p[0], u * u * at[1] + 2 * u * t * c[1] + t * t * p[1]]);
    }
    at = p;
    control = c;
  };
  const smooth = (p) => quad([2 * at[0] - control[0], 2 * at[1] - control[1]], p);
  points.push(at);
  quad([341, 845], [250.5, 720.5]);
  smooth([160, 444]);
  line([160, 200]);
  line([480, 80]);
  line([800, 200]);
  line([800, 444]);
  quad([800, 596], [709.5, 720.5]);
  smooth([480, 880]);
  return points;
}

function inside(points, x, y) {
  let hit = false;
  for (let i = 0, j = points.length - 1; i < points.length; j = i++) {
    const [xi, yi] = points[i];
    const [xj, yj] = points[j];
    if (yi > y !== yj > y && x < ((xj - xi) * (y - yi)) / (yj - yi) + xi) hit = !hit;
  }
  return hit;
}

function crcChunk(type, data) {
  const body = Buffer.concat([Buffer.from(type, "ascii"), data]);
  const length = Buffer.alloc(4);
  length.writeUInt32BE(data.length);
  const crc = Buffer.alloc(4);
  crc.writeUInt32BE(zlib.crc32(body));
  return Buffer.concat([length, body, crc]);
}

// A `size` × `size` PNG of the shield.
export function shieldPng(size = 512) {
  const outline = shieldOutline();
  const scale = 960 / size;
  const samples = 4;
  const rows = [];
  for (let py = 0; py < size; py++) {
    const row = Buffer.alloc(1 + size * 4);
    for (let px = 0; px < size; px++) {
      let covered = 0;
      for (let sy = 0; sy < samples; sy++)
        for (let sx = 0; sx < samples; sx++) {
          if (inside(outline, (px + (sx + 0.5) / samples) * scale, (py + (sy + 0.5) / samples) * scale)) covered++;
        }
      // A pastel lilac shield, a little translucent, on the theme's pink.
      const a = (0.85 * covered) / (samples * samples);
      const mix = (bg, fg) => Math.round(bg * (1 - a) + fg * a);
      row.set([mix(0xff, 0xb0), mix(0xe6, 0x84), mix(0xf1, 0xde), 255], 1 + px * 4);
    }
    rows.push(row);
  }
  const header = Buffer.alloc(13);
  header.writeUInt32BE(size, 0);
  header.writeUInt32BE(size, 4);
  header.set([8, 6, 0, 0, 0], 8); // 8-bit RGBA
  return Buffer.concat([
    Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
    crcChunk("IHDR", header),
    crcChunk("IDAT", zlib.deflateSync(Buffer.concat(rows), { level: 9 })),
    crcChunk("IEND", Buffer.alloc(0)),
  ]);
}
