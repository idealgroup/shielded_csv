import dotenv from "dotenv";
dotenv.config({ path: ".env.local" });
import crypto from "node:crypto";
import http from "node:http";
import https from "node:https";
import fs from "node:fs";
import path from "node:path";
import { WebSocket, WebSocketServer } from "ws";
import bolt11 from "light-bolt11-decoder";
import bwipjs from "bwip-js";

const PORT = process.env.PORT || 3000;
const SESSION_COOKIE = "sid";
const SESSION_MAX_AGE_SECONDS = 60 * 60 * 24 * 365;
const ONBOARDING_ROOM_TTL_MS = 5 * 60 * 1000;
const RAW_BITREFILL_API_BASE = process.env.BITREFILL_API_BASE_URL || process.env.BITREFILL_API_BASE || "https://api.bitrefill.com/v2";
const BITREFILL_API_BASE = `${RAW_BITREFILL_API_BASE.replace(/\/+$/, "")}${RAW_BITREFILL_API_BASE.replace(/\/+$/, "").endsWith("/v2") ? "" : "/v2"}`;
const BITREFILL_COUNTRY = process.env.BITREFILL_COUNTRY || "US";
const BITREFILL_INCLUDE_TEST_PRODUCTS = process.env.BITREFILL_INCLUDE_TEST_PRODUCTS === "1";
const BITREFILL_POLL_ATTEMPTS = Number(process.env.BITREFILL_POLL_ATTEMPTS || 30);
const BITREFILL_POLL_INTERVAL_MS = Number(process.env.BITREFILL_POLL_INTERVAL_MS || 2000);
const STATIC_ROOT = path.join(process.cwd(), "client");
// HTTPS when key.pem/cert.pem exist, plain HTTP otherwise (local development
// on localhost, which browsers treat as a secure context).
const keyPath = path.join(process.cwd(), "key.pem");
const certPath = path.join(process.cwd(), "cert.pem");
const TLS = fs.existsSync(keyPath) && fs.existsSync(certPath);

const onboardingRooms = new Map();
// Coin handoffs awaiting pickup, keyed by recipient address: a sender drops
// the coin code here and the recipient's wallet polls for its addresses.
const COIN_TTL_MS = 24 * 60 * 60 * 1000;
const coinMailbox = new Map();
const giftCardPurchases = new Map();
const giftCardPendingPurchases = new Map();

// Simple JSON helpers
function json(res, status, data) {
  res.writeHead(status, { "Content-Type": "application/json" });
  res.end(JSON.stringify(data));
}

function parseCookies(header = "") {
  const cookies = {};
  for (const part of header.split(";")) {
    const [rawName, ...rawValue] = part.trim().split("=");
    if (!rawName || !rawValue.length) continue;
    try {
      cookies[rawName] = decodeURIComponent(rawValue.join("="));
    } catch {
      cookies[rawName] = rawValue.join("=");
    }
  }
  return cookies;
}

function randomToken(bytes = 24) {
  return crypto.randomBytes(bytes).toString("base64url");
}

function sessionCookie(sid) {
  const secure = TLS ? " Secure;" : "";
  return `${SESSION_COOKIE}=${encodeURIComponent(sid)}; Path=/; HttpOnly;${secure} SameSite=Lax; Max-Age=${SESSION_MAX_AGE_SECONDS}`;
}

function ensureSession(req, res) {
  const cookies = parseCookies(req.headers.cookie);
  let sid = cookies[SESSION_COOKIE];
  if (!sid || !/^[A-Za-z0-9_-]{24,}$/.test(sid)) {
    sid = randomToken();
    res.setHeader("Set-Cookie", sessionCookie(sid));
  }
  req.sessionId = sid;
  return sid;
}

function readBody(req) {
  return new Promise((resolve) => {
    let body = "";
    req.on("data", (chunk) => (body += chunk));
    req.on("end", () => resolve(body ? JSON.parse(body) : {}));
  });
}

function hashSecret(secret) {
  return crypto.createHash("sha256").update(secret).digest("hex");
}

function sendWs(ws, data) {
  if (ws && ws.readyState === WebSocket.OPEN) {
    ws.send(JSON.stringify(data));
  }
}

function closeWs(ws, code = 1000, reason = "") {
  if (ws && ws.readyState === WebSocket.OPEN) {
    ws.close(code, reason);
  }
}

function cleanupOnboardingRoom(roomId, notify = null) {
  const room = onboardingRooms.get(roomId);
  if (!room) return;
  if (notify) {
    sendWs(room.senderSocket, notify);
    sendWs(room.receiverSocket, notify);
  }
  clearTimeout(room.timeout);
  closeWs(room.senderSocket, notify ? 4000 : 1000, notify?.error || "");
  closeWs(room.receiverSocket, notify ? 4000 : 1000, notify?.error || "");
  onboardingRooms.delete(roomId);
}

function createOnboardingRoom(senderSessionId) {
  const id = randomToken(12);
  const secret = randomToken(18);
  const room = {
    id,
    senderSessionId,
    receiverSessionId: null,
    secretHash: hashSecret(secret),
    senderSocket: null,
    receiverSocket: null,
    invoice: null,
    expiresAt: Date.now() + ONBOARDING_ROOM_TTL_MS,
    timeout: null,
  };
  room.timeout = setTimeout(() => {
    cleanupOnboardingRoom(id, { type: "error", error: "Onboarding link expired" });
  }, ONBOARDING_ROOM_TTL_MS);
  onboardingRooms.set(id, room);
  return { room, secret };
}

function getValidOnboardingRoom(roomId, secret) {
  const room = onboardingRooms.get(roomId);
  if (!room || Date.now() > room.expiresAt) {
    return null;
  }
  if (hashSecret(secret || "") !== room.secretHash) {
    return null;
  }
  return room;
}

function getInvoiceAmountMSats(invoice) {
  const decoded = bolt11.decode(invoice);
  const amountSection = decoded.sections.find((section) => section.name === "amount");
  return amountSection ? BigInt(amountSection.value) : null;
}

function bitrefillAuthHeader() {
  if (process.env.BITREFILL_API_KEY) {
    return `Bearer ${process.env.BITREFILL_API_KEY}`;
  }
  if (process.env.BITREFILL_API_ID && process.env.BITREFILL_API_SECRET) {
    return `Basic ${Buffer.from(`${process.env.BITREFILL_API_ID}:${process.env.BITREFILL_API_SECRET}`).toString("base64")}`;
  }
  return null;
}

function requireBitrefill() {
  const authorization = bitrefillAuthHeader();
  if (!authorization) {
    const err = new Error("Bitrefill credentials are not configured");
    err.status = 503;
    throw err;
  }
  return authorization;
}

async function bitrefillFetch(pathOrUrl, options = {}) {
  const authorization = requireBitrefill();
  const url = pathOrUrl.startsWith("http") ? pathOrUrl : `${BITREFILL_API_BASE}${pathOrUrl}`;
  const res = await fetch(url, {
    ...options,
    headers: {
      Authorization: authorization,
      "Content-Type": "application/json",
      ...(options.headers || {}),
    },
  });
  const text = await res.text();
  let payload = {};
  try {
    payload = text ? JSON.parse(text) : {};
  } catch {
    payload = { message: text };
  }
  if (!res.ok) {
    const err = new Error(payload.message || payload.error || payload.error_code || `Bitrefill request failed (${res.status})`);
    err.status = res.status;
    err.payload = payload;
    throw err;
  }
  return payload;
}

function bitrefillData(payload) {
  return payload && Object.prototype.hasOwnProperty.call(payload, "data") ? payload.data : payload;
}

function bitrefillProductImage(product) {
  return `https://cdn.bitrefill.com/primg/w250h100i1/${product.image || product.id}.webp`;
}

function normalizeBitrefillProduct(product) {
  return {
    id: product.id,
    name: product.name,
    type: product.type,
    country: product.country_code || product.country,
    currency: product.currency || "USD",
    in_stock: product.in_stock !== false && product.inStock !== false && product.status !== "out_of_stock",
    recipient_type: product.recipient_type || null,
    categories: Array.isArray(product.categories) ? product.categories : [],
    packages: Array.isArray(product.packages) ? product.packages.map((pkg) => ({
      package_id: pkg.package_id || pkg.id,
      value: Number(pkg.value ?? pkg.amount),
    })).filter((pkg) => pkg.package_id && Number.isFinite(pkg.value)) : [],
    range: product.range ? {
      min: Number(product.range.min),
      max: Number(product.range.max),
      step: Number(product.range.step || 1),
    } : null,
    image_url: bitrefillProductImage(product),
  };
}

function isGiftCardProduct(product) {
  const type = String(product.type || "").toLowerCase();
  const categories = Array.isArray(product.categories) ? product.categories.join(" ").toLowerCase() : String(product.category || "").toLowerCase();
  const recipientType = String(product.recipient_type || "").toLowerCase();
  return type === "gift_card" || type === "giftcard" || recipientType === "none" || (!categories.includes("refill") && recipientType !== "phone_number");
}

async function getBitrefillProduct(productId) {
  const payload = await bitrefillFetch(`/products/${encodeURIComponent(productId)}`);
  const product = normalizeBitrefillProduct(bitrefillData(payload));
  if (!isGiftCardProduct(product) || !product.in_stock) {
    const err = new Error("Gift card is unavailable");
    err.status = 404;
    throw err;
  }
  return product;
}

function isBitrefillTestProduct(product) {
  return /^test-/i.test(product.id || "") || /\btest\b/i.test(product.name || "");
}

async function searchBitrefillProducts(query, country = BITREFILL_COUNTRY) {
  const params = new URLSearchParams({
    q: query,
    country,
    limit: "20",
    include_test_products: BITREFILL_INCLUDE_TEST_PRODUCTS ? "true" : "false",
  });
  const payload = await bitrefillFetch(`/products/search?${params.toString()}`);
  const products = bitrefillData(payload) || [];
  return products
    .filter((product) => !product.country_code || product.country_code === country || (BITREFILL_INCLUDE_TEST_PRODUCTS && isBitrefillTestProduct(product)))
    .filter(isGiftCardProduct)
    .map(normalizeBitrefillProduct)
    .filter((product) => product.id && product.name && product.in_stock)
    .slice(0, 8);
}

function amountToCents(amount) {
  return Math.round(Number(amount) * 100);
}

function describePackageValues(product) {
  return product.packages.map((pkg) => `${product.currency} ${pkg.value.toFixed(2)}`).join(", ");
}

function buildBitrefillPurchaseItem(product, amount) {
  const value = Number(amount);
  if (!Number.isFinite(value) || value <= 0) {
    const err = new Error("Gift card amount is required");
    err.status = 400;
    throw err;
  }
  const cents = amountToCents(value);
  const matchingPackage = product.packages.find((pkg) => amountToCents(pkg.value) === cents);
  if (matchingPackage) {
    return { product_id: product.id, package_id: matchingPackage.package_id, quantity: 1 };
  }
  if (product.range) {
    const min = amountToCents(product.range.min);
    const max = amountToCents(product.range.max);
    const step = Math.max(1, amountToCents(product.range.step));
    if (cents >= min && cents <= max && (cents - min) % step === 0) {
      return { product_id: product.id, value, quantity: 1 };
    }
  }
  const err = new Error(product.packages.length
    ? `Choose one of: ${describePackageValues(product)}`
    : `Amount must be between ${product.currency} ${product.range?.min?.toFixed(2)} and ${product.currency} ${product.range?.max?.toFixed(2)}`);
  err.status = 400;
  throw err;
}

function findLightningInvoice(value) {
  if (typeof value === "string" && /^(lnbc|lntb|lnbcrt)/i.test(value)) return value;
  if (!value || typeof value !== "object") return null;
  for (const child of Object.values(value)) {
    const found = findLightningInvoice(child);
    if (found) return found;
  }
  return null;
}

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

async function pollBitrefillInvoice(invoiceId) {
  let invoice = null;
  for (let attempt = 0; attempt < BITREFILL_POLL_ATTEMPTS; attempt += 1) {
    invoice = bitrefillData(await bitrefillFetch(`/invoices/${encodeURIComponent(invoiceId)}`));
    if (["complete", "denied", "payment_error"].includes(invoice.status)) return invoice;
    await sleep(BITREFILL_POLL_INTERVAL_MS);
  }
  return invoice;
}

async function pollBitrefillOrder(orderId) {
  let order = null;
  for (let attempt = 0; attempt < BITREFILL_POLL_ATTEMPTS; attempt += 1) {
    order = bitrefillData(await bitrefillFetch(`/orders/${encodeURIComponent(orderId)}`));
    if (["delivered", "failed", "refunded"].includes(order.status)) return order;
    await sleep(BITREFILL_POLL_INTERVAL_MS);
  }
  return order;
}

function firstOrderId(invoice) {
  const order = Array.isArray(invoice.orders) ? invoice.orders[0] : null;
  return order?.id || order?.order_id || invoice.order_id || null;
}

function purchaseResponse(purchase) {
  return {
    id: purchase.id,
    product: purchase.product,
    amount: purchase.amount,
    currency: purchase.currency,
    status: purchase.status,
    redemption: purchase.redemption,
  };
}

function barcodeBcid(format, value) {
  const text = String(format || "").toLowerCase().replace(/[^a-z0-9]/g, "");
  if (text.includes("qr")) return "qrcode";
  if (text.includes("ean13")) return "ean13";
  if (text.includes("ean8")) return "ean8";
  if (text.includes("upca")) return "upca";
  if (text.includes("pdf417")) return "pdf417";
  if (text.includes("datamatrix")) return "datamatrix";
  if (text.includes("code39")) return "code39";
  if (text.includes("code128") || value) return "code128";
  return null;
}

function renderBarcodeSvg(redemption) {
  const value = redemption?.barcode_value || redemption?.code;
  if (!value) return null;
  const bcid = barcodeBcid(redemption?.barcode_format, value);
  if (!bcid) return null;
  return bwipjs.toSVG({
    bcid,
    text: String(value),
    scale: 3,
    height: bcid === "qrcode" ? 32 : 18,
    includetext: bcid !== "qrcode",
    textxalign: "center",
    backgroundcolor: "ffffff",
  });
}

// Static file serving
function serveStatic(res, filePath) {
  const ext = path.extname(filePath);
  const types = {
    ".html": "text/html",
    ".css": "text/css",
    ".js": "application/javascript",
    ".json": "application/json",
    ".png": "image/png",
    ".ico": "image/x-icon",
    ".wasm": "application/wasm",
  };
  const content = fs.readFileSync(filePath);
  const headers = { "Content-Type": types[ext] || "application/octet-stream" };
  if (ext === ".html" || ext === ".js") {
    headers["Cache-Control"] = "no-store";
  }
  res.writeHead(200, headers);
  res.end(content);
}

// API routes
const routes = {
  "GET /api/giftcards/search": async (req, res) => {
    const requestUrl = new URL(req.url, `https://${req.headers.host || "localhost"}`);
    const q = (requestUrl.searchParams.get("q") || "").trim();
    if (q.length < 2 || q.length > 100) {
      return json(res, 200, { products: [] });
    }
    const country = requestUrl.searchParams.get("country") || BITREFILL_COUNTRY;
    const products = await searchBitrefillProducts(q, country);
    json(res, 200, { products, country });
  },

  "POST /api/giftcards/purchase": async (req, res) => {
    const { product_id, amount } = await readBody(req);
    if (!product_id) {
      return json(res, 400, { error: "product_id is required" });
    }

    const product = await getBitrefillProduct(product_id);
    const item = buildBitrefillPurchaseItem(product, amount);
    const invoice = bitrefillData(await bitrefillFetch("/invoices", {
      method: "POST",
      body: JSON.stringify({
        products: [item],
        payment_method: "lightning",
      }),
    }));
    const lightningInvoice = findLightningInvoice(invoice?.payment);
    if (!lightningInvoice) {
      return json(res, 502, { error: "Bitrefill did not return a Lightning invoice" });
    }
    if (getInvoiceAmountMSats(lightningInvoice) === null) {
      return json(res, 502, { error: "Bitrefill returned an amountless Lightning invoice" });
    }

    const pendingId = randomToken(12);
    giftCardPendingPurchases.set(pendingId, {
      id: pendingId,
      sessionId: req.sessionId,
      product,
      amount: Number(amount),
      currency: product.currency,
      bitrefillInvoiceId: invoice.id,
      createdAt: Date.now(),
    });
    json(res, 201, {
      purchase_id: pendingId,
      lightning_invoice: lightningInvoice,
      invoice_id: invoice.id,
      product: {
        id: product.id,
        name: product.name,
        image_url: product.image_url,
      },
      amount: Number(amount),
      currency: product.currency,
    });
  },

  "POST /api/giftcards/complete": async (req, res) => {
    const { purchase_id, payment_id } = await readBody(req);
    const pending = giftCardPendingPurchases.get(purchase_id);
    if (!pending || pending.sessionId !== req.sessionId) {
      return json(res, 404, { error: "Gift card purchase not found" });
    }

    const completedInvoice = await pollBitrefillInvoice(pending.bitrefillInvoiceId);
    if (!completedInvoice || completedInvoice.status !== "complete") {
      return json(res, 502, { error: completedInvoice?.status ? `Bitrefill invoice ${completedInvoice.status}` : "Bitrefill invoice did not complete" });
    }
    const orderId = firstOrderId(completedInvoice);
    if (!orderId) {
      return json(res, 502, { error: "Bitrefill did not return an order" });
    }
    const order = await pollBitrefillOrder(orderId);
    if (!order || order.status !== "delivered") {
      return json(res, 502, { error: order?.status ? `Gift card ${order.status}` : "Gift card delivery timed out" });
    }

    const purchase = {
      id: randomToken(12),
      sessionId: req.sessionId,
      product: {
        id: pending.product.id,
        name: pending.product.name,
        image_url: pending.product.image_url,
      },
      amount: pending.amount,
      currency: pending.currency,
      status: order.status,
      invoiceId: completedInvoice.id,
      orderId,
      paymentId: payment_id || null,
      redemption: order.redemption_info || {},
    };
    giftCardPendingPurchases.delete(pending.id);
    giftCardPurchases.set(purchase.id, purchase);
    json(res, 200, { giftcard: purchaseResponse(purchase) });
  },

  "POST /api/coins": async (req, res) => {
    const { address, coin } = await readBody(req);
    if (!/^[0-9a-f]{64}$/i.test(String(address || ""))) {
      return json(res, 400, { error: "Invalid address" });
    }
    const handoff = String(coin || "").trim();
    if (!/^[0-9a-f]{190,}$/i.test(handoff)) {
      return json(res, 400, { error: "Invalid coin handoff" });
    }
    const key = address.toLowerCase();
    const list = coinMailbox.get(key) || [];
    list.push({ coin: handoff, at: Date.now() });
    coinMailbox.set(key, list);
    json(res, 201, { ok: true });
  },

  "GET /api/coins": async (req, res) => {
    const requestUrl = new URL(req.url, `https://${req.headers.host || "localhost"}`);
    const addresses = (requestUrl.searchParams.get("addresses") || "")
      .split(",")
      .map((a) => a.trim().toLowerCase())
      .filter((a) => /^[0-9a-f]{64}$/.test(a));
    const cutoff = Date.now() - COIN_TTL_MS;
    const coins = [];
    for (const address of addresses) {
      const list = coinMailbox.get(address);
      if (!list) continue;
      for (const entry of list) {
        if (entry.at >= cutoff) coins.push({ address, coin: entry.coin });
      }
      coinMailbox.delete(address);
    }
    json(res, 200, { coins });
  },

  "POST /api/onboard/rooms": async (req, res) => {
    const { room, secret } = createOnboardingRoom(req.sessionId);
    json(res, 201, {
      room_id: room.id,
      secret,
      expires_at: new Date(room.expiresAt).toISOString(),
    });
  },

  "POST /api/onboard/paid": async (req, res) => {
    const { room_id, transfer_id, status, amount_sats } = await readBody(req);
    const room = onboardingRooms.get(room_id);
    if (!room || room.senderSessionId !== req.sessionId) {
      return json(res, 404, { error: "Onboarding room not found" });
    }
    sendWs(room.receiverSocket, {
      type: "paid",
      transfer_id,
      status,
      amount_sats: amount_sats || null,
    });
    sendWs(room.senderSocket, {
      type: "payment_sent",
      transfer_id,
      status,
    });
    json(res, 200, { ok: true });
  },
};

const handler = async (req, res) => {
  ensureSession(req, res);

  // CORS
  res.setHeader("Access-Control-Allow-Origin", "*");
  res.setHeader("Access-Control-Allow-Methods", "GET, POST, OPTIONS");
  res.setHeader("Access-Control-Allow-Headers", "Content-Type");
  if (req.method === "OPTIONS") return res.writeHead(204).end();

  // API routes
  const requestUrl = new URL(req.url, `https://${req.headers.host || "localhost"}`);
  const barcodeMatch = requestUrl.pathname.match(/^\/api\/giftcards\/([^/]+)\/barcode\.svg$/);
  if (req.method === "GET" && barcodeMatch) {
    const purchase = giftCardPurchases.get(decodeURIComponent(barcodeMatch[1]));
    if (!purchase || purchase.sessionId !== req.sessionId) {
      return json(res, 404, { error: "Gift card not found" });
    }
    const svg = renderBarcodeSvg(purchase.redemption);
    if (!svg) {
      return json(res, 404, { error: "Barcode not available" });
    }
    res.writeHead(200, {
      "Content-Type": "image/svg+xml",
      "Cache-Control": "no-store",
    });
    res.end(svg);
    return;
  }

  const routeKey = `${req.method} ${requestUrl.pathname}`;
  if (routes[routeKey]) {
    try {
      await routes[routeKey](req, res);
    } catch (err) {
      console.error(err);
      json(res, err.status || 502, { error: err.message });
    }
    return;
  }

  // Static files
  const root = STATIC_ROOT;
  const requestedPath = requestUrl.pathname === "/" ? "/index.html" : decodeURIComponent(requestUrl.pathname);
  const filePath = path.join(root, requestedPath);
  const relativePath = path.relative(root, filePath);
  if (relativePath.startsWith("..") || path.isAbsolute(relativePath)) {
    return json(res, 403, { error: "Forbidden" });
  }
  if (fs.existsSync(filePath) && fs.statSync(filePath).isFile()) {
    return serveStatic(res, filePath);
  }

  json(res, 404, { error: "Not found" });
};

async function handleOnboardingJoin(ws, req, msg) {
  const roomId = msg.room_id || new URL(req.url, `https://${req.headers.host || "localhost"}`).searchParams.get("room_id");
  const room = getValidOnboardingRoom(roomId, msg.secret);
  if (!room) {
    sendWs(ws, { type: "error", error: "Invalid or expired onboarding link" });
    closeWs(ws, 4001, "invalid_onboarding_link");
    return;
  }

  if (msg.role === "sender") {
    if (room.senderSessionId !== req.sessionId) {
      sendWs(ws, { type: "error", error: "This onboarding room belongs to another session" });
      closeWs(ws, 4003, "wrong_sender_session");
      return;
    }
    room.senderSocket = ws;
    ws.onboardingRoomId = room.id;
    ws.onboardingRole = "sender";
    sendWs(ws, { type: "joined", role: "sender", room_id: room.id });
    if (room.invoice) {
      sendWs(ws, { type: "receiver_ready", room_id: room.id, invoice: room.invoice });
    }
    return;
  }

  if (msg.role === "receiver") {
    if (room.receiverSocket && room.receiverSocket.readyState === WebSocket.OPEN) {
      sendWs(ws, { type: "error", error: "This onboarding link was already scanned" });
      closeWs(ws, 4004, "receiver_exists");
      return;
    }
    room.receiverSocket = ws;
    room.receiverSessionId = req.sessionId;
    ws.onboardingRoomId = room.id;
    ws.onboardingRole = "receiver";
    sendWs(ws, { type: "joined", role: "receiver", room_id: room.id });
    return;
  }

  sendWs(ws, { type: "error", error: "Unknown onboarding role" });
  closeWs(ws, 4002, "unknown_role");
}

function handleOnboardingRoomMessage(ws, msg) {
  const room = onboardingRooms.get(ws.onboardingRoomId);
  if (!room) {
    sendWs(ws, { type: "error", error: "Onboarding room expired" });
    closeWs(ws, 4001, "onboarding_room_expired");
    return;
  }

  if (ws.onboardingRole === "receiver" && msg.type === "receiver_ready") {
    const invoice = String(msg.invoice || "").trim();
    if (!invoice || invoice.length > 4096 || !/^ln/i.test(invoice)) {
      sendWs(ws, { type: "error", error: "Invalid receiver invoice" });
      return;
    }
    room.invoice = invoice;
    sendWs(ws, { type: "wallet_ready", room_id: room.id });
    sendWs(room.senderSocket, { type: "receiver_ready", room_id: room.id, invoice: room.invoice });
    return;
  }

  sendWs(ws, { type: "error", error: "Unsupported onboarding message" });
}

const server = TLS
  ? https.createServer({ key: fs.readFileSync(keyPath), cert: fs.readFileSync(certPath) }, handler)
  : http.createServer(handler);
const wss = new WebSocketServer({ noServer: true });

wss.on("connection", (ws, req) => {
  ws.on("message", async (raw) => {
    let msg;
    try {
      msg = JSON.parse(raw.toString());
    } catch {
      sendWs(ws, { type: "error", error: "Invalid websocket message" });
      return;
    }
    try {
      if (msg.type === "join") {
        await handleOnboardingJoin(ws, req, msg);
      } else {
        handleOnboardingRoomMessage(ws, msg);
      }
    } catch (err) {
      console.error(err);
      sendWs(ws, { type: "error", error: err.message });
      closeWs(ws, 1011, "onboarding_error");
    }
  });

  ws.on("close", () => {
    const room = onboardingRooms.get(ws.onboardingRoomId);
    if (!room) return;
    if (room.senderSocket === ws) room.senderSocket = null;
    if (room.receiverSocket === ws) room.receiverSocket = null;
  });
});

server.on("upgrade", (req, socket, head) => {
  const requestUrl = new URL(req.url, `https://${req.headers.host || "localhost"}`);
  if (requestUrl.pathname !== "/api/onboard/ws") {
    socket.destroy();
    return;
  }
  const cookies = parseCookies(req.headers.cookie);
  req.sessionId = cookies[SESSION_COOKIE];
  if (!req.sessionId) {
    socket.destroy();
    return;
  }
  wss.handleUpgrade(req, socket, head, (ws) => {
    wss.emit("connection", ws, req);
  });
});

server.listen(PORT, () => {
  console.log(`Listening on ${TLS ? "https" : "http"}://localhost:${PORT}`);
});
