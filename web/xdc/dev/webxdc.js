// A stand-in for the webxdc.js Delta Chat gives an app: enough of the API for
// the mini-app, with the fake bot (fake-bot.mjs) on the other end of the
// status updates. Updates are kept in sessionStorage and replayed to the
// listener on load, as the real host replays them. Served by serve.mjs in
// place of the host's.
(() => {
  const KEY = "webxdc-dev-updates";
  let log = [];
  try {
    log = JSON.parse(sessionStorage.getItem(KEY)) ?? [];
  } catch {}
  let listener = null;
  let serial = log.length;
  const bot = { onUpdate: () => {} };

  const deliver = (update) => {
    serial += 1;
    // Serialised, as the host does: the app never shares objects with the bot.
    const entry = JSON.parse(JSON.stringify({ ...update, serial, max_serial: serial }));
    log.push(entry);
    try {
      sessionStorage.setItem(KEY, JSON.stringify(log.slice(-200)));
    } catch {}
    if (listener) listener(entry);
  };

  window.webxdc = {
    selfAddr: "owner@example.org",
    selfName: "Owner",
    sendUpdateInterval: 1000,
    sendUpdateMaxSize: 100 * 1024,
    sendUpdate(update) {
      deliver(update);
      bot.onUpdate(update.payload);
    },
    setUpdateListener(cb, since = 0) {
      listener = cb;
      for (const entry of log) if (entry.serial > since) cb(entry);
      return Promise.resolve();
    },
    sendToChat(message) {
      console.log("webxdc.sendToChat", message);
      const box = document.createElement("pre");
      box.textContent = `sendToChat: ${JSON.stringify(message)}`;
      box.style.cssText = "position:fixed;left:8px;bottom:8px;max-width:90vw;overflow:auto;background:#ff0;color:#000;padding:8px;font:11px monospace;z-index:9999;white-space:pre-wrap;word-break:break-all";
      document.body.append(box);
      setTimeout(() => box.remove(), 6000);
      return Promise.resolve();
    },
    importFiles() {
      return Promise.resolve([]);
    },
    getAllUpdates() {
      return Promise.resolve(log);
    },
  };

  // The bot answers through the same channel the host would.
  // Fetched afresh each load: a browser keeps module scripts across reloads.
  import(`./dev/fake-bot.mjs?t=${Date.now()}`).then(({ makeBot }) => {
    const made = makeBot((payload) => deliver({ payload }));
    bot.onUpdate = made.onUpdate;
    window.fakeBot = made;
    // A fresh page gets the snapshot afresh; a reload has it replayed.
    if (!log.some((u) => u.payload?.push)) made.start();
  });
})();
