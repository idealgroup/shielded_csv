// Drawing a payment QR, shared by the page and the QR worker (qr-worker.js):
// a canvas or an OffscreenCanvas, so it runs in either.
import "./qr-encoder.js";

const SHIELD_ICON = "M480-80q-139-35-229.5-159.5T160-516v-244l320-120 320 120v244q0 152-90.5 276.5T480-80Z";
export const QR_QUIET = 6;

// The code's edge is ragged: extra black modules in the border, thinning out
// with distance, so the code dissolves into it in one colour. QR_SCATTER[d - 1]
// is the chance of a module d modules outside the code; the border beyond
// stays white, and so does the surround of each finder pattern, which readers
// find the code by.
const QR_SCATTER = [0.6, 0.35, 0.15, 0.05];
const FINDER_CLEAR = 3;

// A number in [0, 1) fixed by the text and the module, so a QR always looks
// the same.
function scatterRandom(text, row, col) {
  let h = 2166136261;
  for (let i = 0; i < text.length; i++) h = Math.imul(h ^ text.charCodeAt(i), 16777619);
  h = Math.imul(h ^ row, 0x85ebca6b) ^ Math.imul(h ^ col, 0xc2b2ae35);
  h = Math.imul(h ^ (h >>> 16), 0x85ebca6b);
  h = Math.imul(h ^ (h >>> 13), 0xc2b2ae35);
  return ((h ^ (h >>> 16)) >>> 0) / 2 ** 32;
}

// Whether the module at `row`, `col` of an `n`-module QR (quiet zone
// included) is an extra black one in the border.
function scattered(text, row, col, n) {
  const side = n - 2 * QR_QUIET;
  const [r, c] = [row - QR_QUIET, col - QR_QUIET];
  const outside = (v) => (v < 0 ? -v : v >= side ? v - side + 1 : 0);
  const p = QR_SCATTER[Math.max(outside(r), outside(c)) - 1];
  if (!p) return false;
  const gap = (v, lo) => (v < lo ? lo - v : v > lo + 6 ? v - lo - 6 : 0);
  for (const [fr, fc] of [[0, 0], [0, side - 7], [side - 7, 0]]) {
    if (Math.max(gap(r, fr), gap(c, fc)) <= FINDER_CLEAR) return false;
  }
  return scatterRandom(text, row, col) < p;
}

// The shield at the centre of a QR `size` pixels a side.
export function qrShield(size) {
  const scale = (size * 0.2) / 960;
  const shield = new Path2D();
  shield.addPath(new Path2D(SHIELD_ICON), { a: scale, b: 0, c: 0, d: scale, e: size * 0.4, f: size * 0.6 });
  return shield;
}

let probe = null;

// A QR on `canvas`, a shield in its centre with no module within about one
// module of it (level H corrects for the ones left out). `count`: its
// modules a side, the quiet zone included.
export function drawQr(text, size, canvas) {
  probe ??= (typeof OffscreenCanvas === "function" ? new OffscreenCanvas(1, 1) : document.createElement("canvas")).getContext("2d");
  const shield = qrShield(size);
  let count = 0;
  const clear = (row, col, n) => {
    count = n;
    const unit = size / n;
    const [x, y] = [(col + 0.5) * unit, (row + 0.5) * unit];
    if (Math.abs(x - size / 2) > size * 0.15 || Math.abs(y - size / 2) > size * 0.15) return false;
    probe.lineWidth = 2.8 * unit;
    return probe.isPointInPath(shield, x, y) || probe.isPointInStroke(shield, x, y);
  };
  globalThis.QrCode.render({ text, radius: 0.5, ecLevel: "H", fill: "#000", background: "#fff", quiet: QR_QUIET, size, clear, add: (row, col, n) => scattered(text, row, col, n) }, canvas);
  const ctx = canvas.getContext("2d");
  ctx.fillStyle = "#000";
  ctx.fill(shield);
  return { canvas, count };
}

// Whether a canvas holds a drawing: Safari caps the memory all canvases
// take, and over the cap a new one draws nothing.
export function drawn(canvas) {
  return canvas.getContext("2d").getImageData(0, 0, 1, 1).data[3] > 0;
}
