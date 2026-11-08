// The bridge variant's entry: the transport first, so the page's fetch is
// bridged before the wallet module starts loading the wasm; then the app.
import "./bridge-transport.js";
import "../client/src/chat-main.jsx";
