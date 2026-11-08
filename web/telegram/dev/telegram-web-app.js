// A stand-in for Telegram's Mini App script, for trying the Telegram wallet
// in a plain browser (npm run build:telegram -- --dev): one fake account,
// its storages in this page's localStorage under prefixes, the share sheet
// and close logged. initData is unsigned, so a real relay bot refuses it.
(() => {
  const user = { id: 1, first_name: "Dev" };
  const closers = new Set();
  const store = (prefix) => ({
    setItem(k, v, cb) {
      localStorage.setItem(prefix + k, String(v));
      cb?.(null, true);
    },
    getItem(k, cb) {
      cb(null, localStorage.getItem(prefix + k));
    },
    removeItem(k, cb) {
      localStorage.removeItem(prefix + k);
      cb?.(null, true);
    },
    getItems(keys, cb) {
      cb(null, Object.fromEntries(keys.map((k) => [k, localStorage.getItem(prefix + k) ?? ""])));
    },
    removeItems(keys, cb) {
      for (const k of keys) localStorage.removeItem(prefix + k);
      cb?.(null, true);
    },
    getKeys(cb) {
      cb(null, Object.keys(localStorage).filter((k) => k.startsWith(prefix)).map((k) => k.slice(prefix.length)));
    },
  });
  window.Telegram = {
    WebApp: {
      initData: "",
      initDataUnsafe: { user },
      version: "9.6",
      platform: "dev",
      ready() {},
      expand() {},
      close() {
        console.log("Telegram.WebApp.close()");
      },
      openTelegramLink(url) {
        console.log("Telegram.WebApp.openTelegramLink", url);
      },
      // The scanner as a prompt: paste what the code would have read.
      showScanQrPopup(params, cb) {
        const text = globalThis.prompt?.(params?.text || "Scan") ?? "";
        if (text) cb(text);
        else for (const f of closers) f();
      },
      onEvent(name, f) {
        if (name === "scanQrPopupClosed") closers.add(f);
      },
      offEvent(name, f) {
        closers.delete(f);
      },
      DeviceStorage: store("tg-device:"),
      SecureStorage: store("tg-secure:"),
      CloudStorage: store("tg-cloud:"),
    },
  };
})();
