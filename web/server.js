import dotenv from "dotenv";
dotenv.config({ path: ".env.local" });
import crypto from "node:crypto";
import http from "node:http";
import https from "node:https";
import fs from "node:fs";
import path from "node:path";
import { WebSocket, WebSocketServer } from "ws";

const PORT = process.env.PORT || 3000;
const SESSION_COOKIE = "sid";
const SESSION_MAX_AGE_SECONDS = 60 * 60 * 24 * 365;
const ONBOARDING_ROOM_TTL_MS = 5 * 60 * 1000;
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
  return new Promise((resolve, reject) => {
    let body = "";
    req.on("data", (chunk) => (body += chunk));
    req.on("error", reject);
    req.on("end", () => {
      try {
        resolve(body ? JSON.parse(body) : {});
      } catch {
        reject(Object.assign(new Error("Invalid JSON body"), { status: 400 }));
      }
    });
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
    const requestUrl = new URL(req.url, "http://localhost");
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
  try {
    await route(req, res);
  } catch (err) {
    // A malformed URL is the client's fault; nothing may escape and exit Node.
    const status = err instanceof URIError || err.code === "ERR_INVALID_URL" ? 400 : 500;
    if (status === 500) console.error(err);
    if (!res.headersSent) json(res, status, { error: status === 400 ? "Bad request" : "Internal error" });
    else res.end();
  }
};

async function route(req, res) {
  ensureSession(req, res);

  // CORS
  res.setHeader("Access-Control-Allow-Origin", "*");
  res.setHeader("Access-Control-Allow-Methods", "GET, POST, OPTIONS");
  res.setHeader("Access-Control-Allow-Headers", "Content-Type");
  if (req.method === "OPTIONS") return res.writeHead(204).end();

  // API routes
  const requestUrl = new URL(req.url, "http://localhost");
  const routeKey = `${req.method} ${requestUrl.pathname}`;
  if (routes[routeKey]) {
    try {
      await routes[routeKey](req, res);
    } catch (err) {
      if (!err.status) console.error(err);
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
}

async function handleOnboardingJoin(ws, req, msg) {
  const roomId = msg.room_id || new URL(req.url, "http://localhost").searchParams.get("room_id");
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
  // A malformed frame emits 'error'; unhandled it would exit the process.
  ws.on("error", () => ws.terminate());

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
  let requestUrl;
  try {
    requestUrl = new URL(req.url, "http://localhost");
  } catch {
    socket.destroy();
    return;
  }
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
