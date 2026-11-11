// Draws payment QRs off the page's thread: `{ id, text, size, inverted }` in,
// `{ id, image, count }` out, `image` an ImageBitmap, or null when no canvas
// could be drawn here (the page then draws it itself).
import { drawQr, drawn } from "./qr-draw.js";

self.onmessage = ({ data: { id, text, size, inverted } }) => {
  try {
    const { canvas, count } = drawQr(text, size, new OffscreenCanvas(size, size), inverted);
    if (!drawn(canvas)) return self.postMessage({ id, image: null });
    const image = canvas.transferToImageBitmap();
    self.postMessage({ id, image, count }, [image]);
  } catch {
    self.postMessage({ id, image: null });
  }
};
