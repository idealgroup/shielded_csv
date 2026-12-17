import assert from "node:assert/strict";
import fs from "node:fs/promises";
import test from "node:test";
import jsQR from "jsqr";
import init, { GlassWallet } from "../pkg/glass_wallet.js";

// The encoder's own drawing, rasterized: each dark module is a rectangle
// subpath of the one fill.
function rasterize(plan, size) {
  const rects = [];
  let path = [];
  const flush = () => {
    if (path.length) rects.push(path);
    path = [];
  };
  const ctx = {
    clearRect() {},
    fillRect() {},
    beginPath: flush,
    moveTo(x, y) {
      flush();
      path = [[x, y]];
    },
    lineTo: (x, y) => path.push([x, y]),
    arcTo: (x, y) => path.push([x, y]),
    fill: flush,
  };
  globalThis.QrCode.render({ ...plan, radius: 0, quiet: 3, size, clear: () => false }, { getContext: () => ctx, width: size, height: size });
  const data = new Uint8ClampedArray(size * size * 4).fill(255);
  for (const points of rects) {
    const xs = points.map((p) => p[0]);
    const ys = points.map((p) => p[1]);
    for (let y = Math.min(...ys); y < Math.max(...ys); y++) for (let x = Math.min(...xs); x < Math.max(...xs); x++) data.fill(0, (y * size + x) * 4, (y * size + x) * 4 + 3);
  }
  return data;
}

test("a payment link's QR reads back, and its request parses", async () => {
  globalThis.self = globalThis;
  const { qrPlan } = await import("./qr-draw.js");
  globalThis.Window = class { static [Symbol.hasInstance](value) { return value === globalThis; } };
  globalThis.window = globalThis;
  const saved = new Map();
  globalThis.localStorage = { getItem: (k) => saved.get(k) ?? null, setItem: (k, v) => saved.set(k, v), removeItem: (k) => saved.delete(k) };
  await init({ module_or_path: await fs.readFile(new URL("../pkg/glass_wallet_bg.wasm", import.meta.url)) });
  const network = { publisher: "http://publisher.invalid", courier: "https://courier.invalid", chain: "local", publisher_key: "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5", uniqueness_window: 200, max_anchor_age: 100 };
  GlassWallet.clear_keyfile();
  const { wallet } = await GlassWallet.create(network);
  try {
    const request = await wallet.new_request();
    const { address } = GlassWallet.parse_request(network, request);
    for (const text of [request, wallet.with_terms(request, 5n, "Rent for November, thanks a lot!")]) {
      const link = `https://wallet.test/#pay=${text}`;
      const plan = qrPlan(link);
      assert.equal(plan.ecLevel, "M");
      const size = 800;
      const image = rasterize(plan, size);
      const read = jsQR(image, size, size, { inversionAttempts: "dontInvert" });
      assert.ok(read, "the code reads");
      // The request is in capitals in the code; the link's start is as it was.
      assert.equal(read.data, `https://wallet.test/#pay=${text.toUpperCase()}`);
      const scanned = new URLSearchParams(new URL(read.data).hash.slice(1)).get("pay");
      assert.equal(GlassWallet.parse_request(network, scanned).address, address);
      assert.deepEqual(GlassWallet.parse_request(network, scanned), GlassWallet.parse_request(network, text));
    }
    // A contact's card, a bare request, reads back the same way. With its
    // ML-KEM key it is about 2,260 characters, and its code about 155
    // modules a side with the quiet zone: drawn here at eight pixels each.
    const card = await wallet.public_card();
    assert.ok(card.length > 2000 && card.length <= 2924, `${card.length} characters`);
    const cardPlan = qrPlan(card);
    assert.equal(cardPlan.ecLevel, "M");
    const cardRead = jsQR(rasterize(cardPlan, 1240), 1240, 1240, { inversionAttempts: "dontInvert" });
    assert.ok(cardRead, "the card's code reads");
    assert.equal(cardRead.data, card.toUpperCase());
    assert.equal(GlassWallet.parse_request(network, cardRead.data).address, GlassWallet.parse_request(network, card).address);
    // So does the link My contact hands out, where bytes at level H would
    // fit no code.
    const cardLink = `https://wallet.test/#contact=${card}`;
    const linkPlan = qrPlan(cardLink);
    assert.equal(linkPlan.ecLevel, "M");
    const linkRead = jsQR(rasterize(linkPlan, 1240), 1240, 1240, { inversionAttempts: "dontInvert" });
    assert.ok(linkRead, "the contact link's code reads");
    assert.equal(linkRead.data, `https://wallet.test/#contact=${card.toUpperCase()}`);
    const scannedCard = new URLSearchParams(new URL(linkRead.data).hash.slice(1)).get("contact");
    assert.equal(GlassWallet.parse_request(network, scannedCard).address, GlassWallet.parse_request(network, card).address);
    // Anything else stays bytes at level H.
    assert.deepEqual(qrPlan("https://wallet.test/#gift=abc"), { text: "https://wallet.test/#gift=abc", ecLevel: "H" });
  } finally {
    wallet.free();
  }
});
