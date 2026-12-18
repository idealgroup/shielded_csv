// The wallet's worker (docs/wallet-worker.md): started by wallet-proxy.js,
// it loads the module from the URL the page names and serves it
// (wallet-worker.js) over the page's storage as the page read it.

import init, * as glass from "../pkg/glass_wallet.js";
import { packError, serve } from "./wallet-worker.js";

self.onmessage = async ({ data }) => {
  if (data.t !== "init") return;
  try {
    await init({ module_or_path: data.wasm });
    serve({ glass, port: self, entries: data.entries, scope: self });
    self.postMessage({ t: "ready" });
  } catch (error) {
    self.postMessage({ t: "failed", error: packError(error) });
  }
};
