// The chat wallet as the tests drive it: the bridge transport first, as in
// the app (xdc-bridge/main.js), then the wallet module's exports.
import "../xdc-bridge/bridge-transport.js";
export * from "../client/src/client-wallet.js";
