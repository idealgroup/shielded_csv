// Drawing a payment QR, shared by the page and the QR worker (qr-worker.js):
// a canvas or an OffscreenCanvas, so it runs in either.
import "./qr-encoder.js";

const SHIELD_ICON = "M480-80q-139-35-229.5-159.5T160-516v-244l320-120 320 120v244q0 152-90.5 276.5T480-80Z";
export const QR_QUIET = 3;
// The error correction a payment or contact link's QR is drawn with: the
// shield clears about 6% of the modules, and level M corrects for them.
export const QR_LEVEL = "M";

// What a QR holds and how it is drawn. A payment link's request, a contact
// link's card, and a bare request or card are bech32, which reads in
// capitals too, and capitals take 5.5 bits a character (alphanumeric mode)
// where bytes take 8: a link's start stays as bytes and its request or card
// is written in capitals. A card carries a 1,184-byte ML-KEM key, about
// 2,260 characters in all, which fits no code as bytes at level H. Any other
// text is bytes.
export function qrPlan(text, level = QR_LEVEL) {
  const link = /^(.*[#?&](?:pay|contact)=)([0-9a-z]+)$/.exec(text);
  if (link) return { text: [link[1], { text: link[2].toUpperCase() }], ecLevel: level };
  if (/^[tr]?scsv1[0-9a-z]{30,}$/.test(text)) return { text: [{ text: text.toUpperCase() }], ecLevel: level };
  return { text, ecLevel: "H" };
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
// module of it (the error correction covers the ones left out). `count`: its
// modules a side, the quiet zone included.
export function drawQr(text, size, canvas, level) {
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
  globalThis.QrCode.render({ ...qrPlan(text, level), radius: 0.5, fill: "#000", background: "#fff", quiet: QR_QUIET, size, clear }, canvas);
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
