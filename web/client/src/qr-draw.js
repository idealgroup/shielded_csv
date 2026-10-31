// Drawing a payment QR, shared by the page and the QR worker (qr-worker.js):
// a canvas or an OffscreenCanvas, so it runs in either.
import "./qr-encoder.js";

const SHIELD_ICON = "M480-80q-139-35-229.5-159.5T160-516v-244l320-120 320 120v244q0 152-90.5 276.5T480-80Z";
// The shield's fill: black in the web wallet, a translucent pastel lilac in
// the chat wallet (the modules under it are cleared, so it never has to be
// dark to scan).
export const SHIELD_FILL = typeof XDC !== "undefined" && XDC ? "rgba(176, 132, 222, 0.78)" : "#000";
export const QR_QUIET = 2;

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
  globalThis.QrCode.render({ text, radius: 0.5, ecLevel: "H", fill: "#000", background: "#fff", quiet: QR_QUIET, size, clear }, canvas);
  const ctx = canvas.getContext("2d");
  ctx.fillStyle = SHIELD_FILL;
  ctx.fill(shield);
  return { canvas, count };
}

// Whether a canvas holds a drawing: Safari caps the memory all canvases
// take, and over the cap a new one draws nothing.
export function drawn(canvas) {
  return canvas.getContext("2d").getImageData(0, 0, 1, 1).data[3] > 0;
}
