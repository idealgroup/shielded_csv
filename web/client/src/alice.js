// Alice, a demo contact every wallet gets where network.json names `alice`:
// the base URL of her bot (a wallet on the demo host that pays asks), whose
// `GET {alice}/status` gives `{ name, card, ready, ask_max, ask_every, .. }`.
// She is added once as an ordinary contact (`add_contact(name, card)`), so
// Send pays her and Request asks her (a contact request) like anyone else;
// her bot pays an ask of up to `ask_max`, once per wallet every `ask_every`
// seconds, and declines the rest. Without the key nothing here runs.
//
// To remove her from the app: delete this file, its import and one call in
// main.jsx (`ensureAlice`, in the App's `refresh`), tests/alice.test.js and
// the `./alice.js` line in tests/wallet-metadata-app.test.js, and drop
// `alice` from network.json. Wallets that have her keep her as a contact.

const RETRY_MS = 30_000;

function configured() {
  try {
    return JSON.parse(document.getElementById("network")?.textContent ?? "{}").alice ?? null;
  } catch {
    return null;
  }
}

// By wallet (`key`): done, a retry time, or the add in flight.
const tried = new Map();

// Add Alice to the wallet listed with `contacts` unless a contact already
// has her name (her contact's card becomes the one she issued once she
// accepts, so the name is what tells her). A wallet restored from its words
// or keyfile has her back from its backup and is left as it is. Once per
// wallet and page load; a status not ready, or not answered, is asked again
// after RETRY_MS. Never throws: `add` refused (a name taken meanwhile, by
// another tab or another Alice) ends it for this wallet.
export function ensureAlice({ key, contacts, add, url = configured(), fetch: get = globalThis.fetch, now = Date.now() }) {
  if (!url) return Promise.resolve("off");
  const seen = tried.get(key);
  if (seen === true) return Promise.resolve("done");
  if (seen?.then) return seen;
  if (typeof seen === "number" && now < seen) return Promise.resolve("later");
  if (contacts.some((c) => c.name === "Alice")) {
    tried.set(key, true);
    return Promise.resolve("present");
  }
  const run = (async () => {
    try {
      await null; // in flight (`tried`) before anything is asked
      const status = await get(`${url.replace(/\/+$/, "")}/status`).then((r) => (r.ok ? r.json() : null));
      if (!status?.ready || !status.card || !status.name) {
        tried.set(key, now + RETRY_MS);
        return "later";
      }
      tried.set(key, true);
      if (contacts.some((c) => c.name === status.name)) return "present";
      await add(status.name, status.card);
      return "added";
    } catch {
      if (tried.get(key) !== true) tried.set(key, now + RETRY_MS);
      return tried.get(key) === true ? "refused" : "later";
    }
  })();
  tried.set(key, run);
  return run;
}

// For tests: forget every wallet seen.
export function forgetAlice() {
  tried.clear();
}
