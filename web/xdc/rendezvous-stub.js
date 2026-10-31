// The mini-app's stand-in for client/src/rendezvous.js: the webxdc sandbox
// has no network, so invites and payment links cannot meet through a
// courier. The UI reaches these only on paths the bot's request pool keeps
// closed (a payment link shows only when no request is issued ahead), so
// they simply fail. Nothing is parsed at import.

const UNAVAILABLE = "not available in the chat wallet";

export async function post() {
  throw new Error(UNAVAILABLE);
}

export function watch(secret, direction, onMessage, signal, onError = () => {}) {
  if (!signal?.aborted) onError(new Error(UNAVAILABLE));
}
