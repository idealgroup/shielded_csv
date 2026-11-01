// A stand-in for the webxdc.js Delta Chat gives the bridge variant, with a
// fake bridge bot on the other end of the status updates: `http` is made by
// the dev server against the real node (serve.mjs --bridge, /bridge-http),
// `me` and `card` are answered here, and `relay` loops the sealed payload
// back into this same page as the bridge would push it to the recipient,
// so one page plays both owners (`window.fakeBridge.peer` names the other
// side; a contact card for it can be pushed with `window.fakeBridge.card()`).
// Updates are kept in sessionStorage and replayed on load, as the host does.
(() => {
  const KEY = "webxdc-dev-updates";
  const ME = "alice@example.org";
  const NAME = "Alice";
  const INVITE = "https://i.delta.chat/#FAKEBRIDGE&a=bridge%40example.org&n=Bridge";
  let log = [];
  try {
    log = JSON.parse(sessionStorage.getItem(KEY)) ?? [];
  } catch {}
  let listener = null;
  let serial = log.length;

  const deliver = (update) => {
    serial += 1;
    const entry = JSON.parse(JSON.stringify({ ...update, serial, max_serial: serial }));
    log.push(entry);
    try {
      sessionStorage.setItem(KEY, JSON.stringify(log.slice(-300)));
    } catch {}
    if (listener) listener(entry);
  };
  const push = (payload) => deliver({ payload: { push: payload } });
  const answer = (req, result) => deliver({ payload: { res: req, ...result } });

  const card = (name, addr, key, bridge) =>
    `Forward this message to your Shielded Wallet to add me as a contact. No wallet yet? Tap ${bridge} and the Shielded Relay Bot sets one up; then forward this there.\nShielded Wallet contact: ${name} <${addr}> key=${key} bridge=${bridge}`;

  // The other owner on this fake bridge: this same wallet, under another
  // address, so relays come back to this page.
  const fake = {
    peer: { addr: "bob@example.org", name: "Bob" },
    key: null,
    // Pushes the peer's contact card into the app (its key is this wallet's own).
    card() {
      if (!fake.key) return console.warn("no key yet: Add contact first");
      // With the spare request the last shared card carried, if any.
      const pay = /\b[rt]?scsv1[a-z0-9]+/i.exec(fake.lastCard || window.lastSentToChat?.text || "")?.[0] || null;
      push({ contact: { addr: fake.peer.addr, name: fake.peer.name, key: fake.key, bridge: INVITE, request: pay } });
    },
    // A proof file or a request text the owner forwarded.
    forward(text) {
      if (/^[0-9a-f]{64,}$/i.test(text.trim())) push({ proof: text.trim() });
      else push({ request: text.trim(), forwarded: true });
    },
  };
  window.fakeBridge = fake;

  const calls = {
    async http(a) {
      const res = await fetch("/bridge-http", { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify(a) });
      const out = await res.json();
      if (out.err) throw new Error(out.err);
      return out.ok;
    },
    async me() {
      return { addr: ME, name: NAME, bridge: INVITE };
    },
    async card(a) {
      if (!/^[0-9a-f]{64}$/.test(a?.key || "")) throw new Error("`key` is not a 32-byte hex public key");
      fake.key = a.key;
      return card(NAME, ME, a.key, INVITE);
    },
    async relay(a) {
      if (!a?.to || !a?.payload) throw new Error("relay needs `to` and `payload`");
      // As the bridge delivers it to the recipient, who here is this same
      // page playing the peer: so it arrives as from the peer, whose key on
      // file is this wallet's own.
      setTimeout(() => push({ ...a.payload, from: fake.peer.addr, name: fake.peer.name }), 300);
      return true;
    },
    async ping() {
      return true;
    },
    async link(a) {
      if (!/^Shielded Wallet contact: /.test(a?.card || "")) throw new Error("that is not a card line");
      return INVITE;
    },
    async refresh() {
      console.log("fake bridge: a fresh app would be posted into the chat");
      return true;
    },
  };

  window.webxdc = {
    selfAddr: "hashed-id",
    selfName: NAME,
    sendUpdateInterval: 1000,
    sendUpdateMaxSize: 100 * 1024,
    sendUpdate(update) {
      deliver(update);
      const p = update.payload;
      if (!p || typeof p.req === "undefined") return;
      const fn = calls[p.call];
      setTimeout(async () => {
        try {
          if (!fn) throw new Error(`unknown call ${p.call}`);
          answer(p.req, { ok: (await fn(...(p.args ?? []))) ?? null });
        } catch (e) {
          answer(p.req, { err: String(e.message ?? e) });
        }
      }, 120);
    },
    setUpdateListener(cb, since = 0) {
      listener = cb;
      for (const entry of log) if (entry.serial > since) cb(entry);
      return Promise.resolve();
    },
    sendToChat(message) {
      console.log("webxdc.sendToChat", message);
      const box = document.createElement("pre");
      box.textContent = `sendToChat: ${JSON.stringify({ ...message, file: message.file ? { name: message.file.name, bytes: (message.file.base64 || "").length } : undefined })}`;
      box.style.cssText = "position:fixed;left:8px;bottom:8px;max-width:90vw;overflow:auto;background:#ff0;color:#000;padding:8px;font:11px monospace;z-index:9999;white-space:pre-wrap;word-break:break-all";
      document.body.append(box);
      setTimeout(() => box.remove(), 6000);
      window.lastSentToChat = message;
      // Kept across reloads, so a backup can be restored into a fresh wallet.
      if (message.file?.base64) {
        try {
          sessionStorage.setItem("webxdc-dev-last-file", JSON.stringify(message.file));
        } catch {}
      }
      return Promise.resolve();
    },
    // The last backup sent, handed back as if picked.
    importFiles() {
      let m = window.lastSentToChat;
      if (!m?.file?.base64) {
        try {
          m = { file: JSON.parse(sessionStorage.getItem("webxdc-dev-last-file")) };
        } catch {}
      }
      if (!m?.file?.base64) return Promise.resolve([]);
      const bytes = Uint8Array.from(atob(m.file.base64), (c) => c.charCodeAt(0));
      return Promise.resolve([new File([bytes], m.file.name)]);
    },
    getAllUpdates() {
      return Promise.resolve(log);
    },
  };

  if (!log.some((u) => u.payload?.push?.me)) setTimeout(() => push({ me: ME, name: NAME, bridge: INVITE }), 200);
})();
