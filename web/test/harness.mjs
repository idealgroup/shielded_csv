// A bridge and its apps, as the tests see them: each app a worker thread
// running the real wallet module against the real local node, the bridge
// here answering the app's calls as the Rust bridge does (node calls
// proxied, `me`, relays between apps) and keeping each app's status-update
// log. An app can be closed and opened again on the same storage, as a
// person closes and reopens the mini-app.
import { spawn } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { Worker } from "node:worker_threads";
import * as esbuild from "esbuild";

const HERE = path.dirname(fileURLToPath(import.meta.url));
const WEB = path.resolve(HERE, "..");
const ROOT = path.resolve(WEB, "..");
export const network = { ...JSON.parse(fs.readFileSync(path.join(WEB, "client/network.json"), "utf8")), courier: null };

// The wallet module bundled for Node: BRIDGE and XDC as the mini-app has
// them, the wasm as bytes read from the package.
export async function bundle(name = "wallet", { entry = "entry.mjs", define = {} } = {}) {
  const out = path.join(HERE, `.build/${name}.mjs`);
  await esbuild.build({
    entryPoints: [path.join(HERE, entry)],
    bundle: true,
    format: "esm",
    platform: "node",
    outfile: out,
    logLevel: "silent",
    define: { XDC: "true", BRIDGE: "true", ...define },
    plugins: [
      {
        name: "wasm-bytes",
        setup(build) {
          build.onResolve({ filter: /\.wasm$/ }, (args) => ({ path: path.resolve(args.resolveDir, args.path), namespace: "wasm-bytes" }));
          build.onLoad({ filter: /.*/, namespace: "wasm-bytes" }, (args) => ({
            contents: `import fs from "node:fs"; export default new Uint8Array(fs.readFileSync(${JSON.stringify(args.path)}));`,
            loader: "js",
          }));
        },
      },
    ],
  });
  return out;
}

// The local node the apps talk to: the one already running at the
// network's addresses, else one started here for the run.
export async function ensureNode() {
  const status = `${network.publisher}/status`;
  if (await up(status)) return () => {};
  const bin = process.env.GLASS_BIN ?? ["target/release/glass", "target/debug/glass"].map((p) => path.join(ROOT, p)).find((p) => fs.existsSync(p));
  if (!bin) throw new Error("no glass binary: cargo build -p glass-cli, or set GLASS_BIN");
  const child = spawn(bin, ["node", "--config", "glass_coins.toml"], { cwd: ROOT, stdio: "ignore" });
  for (let i = 0; i < 100; i++) {
    if (await up(status)) return () => child.kill();
    await sleep(300);
  }
  child.kill();
  throw new Error("the local node did not come up");
}

async function up(url) {
  try {
    return (await fetch(url, { signal: AbortSignal.timeout(1000) })).ok;
  } catch {
    return false;
  }
}

export const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

export async function until(check, { timeout = 30000, every = 500, what = "condition" } = {}) {
  const end = Date.now() + timeout;
  for (;;) {
    const value = await check();
    if (value) return value;
    if (Date.now() > end) throw new Error(`timed out waiting for ${what}`);
    await sleep(every);
  }
}

export class Bridge {
  constructor(bundlePath) {
    this.bundle = bundlePath;
    this.invite = "https://i.delta.chat/#TESTBRIDGE&v=3&i=x&s=y&a=bridge%40test.invalid&n=Shielded+Relay+Bot";
    this.apps = new Map();
    this.keys = new Map();
  }

  app(name) {
    const app = new App(this, name);
    this.apps.set(app.addr, app);
    return app;
  }

  // The same app message on another device of the same profile: the
  // update stream is the one Delta Chat syncs, delivered live to every
  // device with the app open; the storage is that device's own and empty.
  device(app) {
    const twin = new App(this, app.name);
    twin.stream = app.stream;
    app.stream.devices.add(twin);
    return twin;
  }

  // As the Rust bridge answers an app's call.
  async answer(app, call, a = {}) {
    if (process.env.DEBUG) console.error(`[bridge] ${app.name} ${call} ${call === "http" ? `${a.method ?? "GET"} ${a.url}` : call === "relay" ? `to ${a.to} kind ${a.payload?.kind}` : ""}`);
    switch (call) {
      case "http":
        return proxy(a);
      case "me":
        return { addr: app.addr, name: app.name, bridge: this.invite };
      case "ping":
        return true;
      case "relay": {
        const payload = a.payload ?? {};
        if (payload.from_key) this.keys.set(payload.from_key, app);
        const to = this.apps.get(a.to) ?? (a.to_key ? this.keys.get(a.to_key) : null);
        if (!to) throw new Error(`${a.to} is nobody here`);
        to.push({ ...payload, from: app.addr, name: app.name });
        return true;
      }
      default:
        throw new Error(`unknown call ${call}`);
    }
  }

  // A card one owner forwarded to their wallet chat: the bridge's `contact`
  // push, its key and bridge read out of the signed request on the line,
  // as `parse_card` does.
  forwardCard(line, to, parseRequest) {
    const m = /^Shielded Wallet contact: (.+?) <([^>]+)> (\S+)$/.exec(line.trim());
    if (!m) throw new Error(`not a card line: ${line.slice(0, 60)}`);
    const [, name, addr, request] = m;
    const read = parseRequest(request);
    if (read.key) this.keys.set(read.key, this.apps.get(addr));
    to.push({ contact: { addr, name, key: read.key, bridge: read.reply, request } });
  }

  async closeAll() {
    for (const app of this.apps.values()) await app.close();
  }
}

export class App {
  constructor(bridge, name) {
    this.bridge = bridge;
    this.name = name;
    this.addr = `${name.toLowerCase()}@test.invalid`;
    // The app message's update stream, shared by its devices.
    this.stream = { log: [], devices: new Set([this]) };
    this.storage = { local: {}, session: {} };
    this.worker = null;
    this.calls = new Map();
    this.sent = [];
    this.events = [];
    this.ids = 0;
  }

  get log() {
    return this.stream.log;
  }

  async open() {
    if (this.worker) return;
    const worker = new Worker(new URL("./app-worker.mjs", import.meta.url), {
      workerData: { bundle: this.bridge.bundle, network, selfAddr: this.addr, selfName: this.name, storage: this.storage },
    });
    this.worker = worker;
    const ready = new Promise((resolve, reject) => {
      worker.once("error", (e) => {
        console.error(`[${this.name}'s app] ${e.stack}`);
        reject(e);
      });
      worker.on("message", (m) => {
        if (m.t === "ready") resolve();
        else if (m.t === "result") {
          const call = this.calls.get(m.id);
          this.calls.delete(m.id);
          if (!call) return;
          if ("err" in m) call.reject(new Error(m.err));
          else call.resolve(m.ok);
        } else if (m.t === "dump") this.calls.get(m.id)?.resolve(m.storage);
        else if (m.t === "replay") {
          for (const u of this.log) if (u.serial > m.since) worker.postMessage({ t: "deliver", update: u });
          worker.postMessage({ t: "replayed" });
        } else if (m.t === "update") this.onUpdate(m.payload);
        else if (m.t === "sendToChat") this.sent.push(m.message);
        else if (m.t === "event") {
          if (process.env.DEBUG) console.error(`[${this.name}] event ${JSON.stringify(m.event).slice(0, 120)}`);
          this.events.push(m.event);
        }
      });
    });
    await ready;
    if (!this.log.some((u) => u.payload?.push?.me)) this.push({ me: this.addr, name: this.name, bridge: this.bridge.invite });
  }

  async onUpdate(payload) {
    if (!payload) return;
    // The app's own update goes into the stream too, as a host keeps it:
    // replayed at the next open, here and on another device of the profile.
    this.deliver({ payload });
    if (payload.req === undefined) return;
    try {
      const ok = await this.bridge.answer(this, payload.call, payload.args?.[0]);
      this.deliver({ payload: { res: payload.req, ok: ok ?? null } });
    } catch (e) {
      this.deliver({ payload: { res: payload.req, err: String(e.message ?? e) } });
    }
  }

  push(payload) {
    this.deliver({ payload: { push: payload } });
  }

  deliver(update) {
    const serial = this.log.length + 1;
    const entry = { ...update, serial, max_serial: serial };
    this.log.push(entry);
    for (const device of this.stream.devices) device.worker?.postMessage({ t: "deliver", update: entry });
  }

  call(fn, ...args) {
    if (!this.worker) return Promise.reject(new Error(`${this.name}'s app is closed`));
    const id = ++this.ids;
    return new Promise((resolve, reject) => {
      this.calls.set(id, { resolve, reject });
      this.worker.postMessage({ t: "call", id, fn, args });
    });
  }

  // Closed as a person closes the mini-app: its storage kept for the next
  // open, everything in flight gone.
  async close() {
    if (!this.worker) return;
    const id = ++this.ids;
    const dumped = new Promise((resolve) => this.calls.set(id, { resolve, reject: resolve }));
    this.worker.postMessage({ t: "dump", id });
    this.storage = (await Promise.race([dumped, sleep(3000).then(() => null)])) ?? this.storage;
    await this.worker.terminate();
    this.worker = null;
    for (const call of this.calls.values()) call.reject(new Error("app closed"));
    this.calls.clear();
  }
}

// A node call on the app's behalf, as the bridge's proxy answers it.
async function proxy(a) {
  const init = { method: a.method || "GET", headers: {} };
  if (a.headers?.["content-type"]) init.headers["content-type"] = a.headers["content-type"];
  if (typeof a.body === "string") init.body = a.body;
  else if (typeof a.body_b64 === "string") init.body = Buffer.from(a.body_b64, "base64");
  const upstream = await fetch(a.url, init);
  const type = upstream.headers.get("content-type") || "";
  const bytes = Buffer.from(await upstream.arrayBuffer());
  const out = { status: upstream.status, content_type: type };
  try {
    if (type.startsWith("application/octet-stream")) throw new Error("binary");
    out.body = new TextDecoder("utf-8", { fatal: true }).decode(bytes);
  } catch {
    out.body_b64 = bytes.toString("base64");
  }
  return out;
}
