// The Telegram wallet as the tests drive it: the Telegram host first, as in
// the app (telegram/main.js), then the wallet module's exports.
import { boot } from "../telegram/host.js";

await boot();
export * from "../client/src/client-wallet.js";
