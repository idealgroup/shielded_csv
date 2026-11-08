// The Telegram wallet's entry: the host first, whose boot puts the device's
// storage back before the wallet modules read it, then the app.
import { boot } from "./host.js";

await boot();
await import("../client/src/chat-main.jsx");
