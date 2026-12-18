import { keepRequestHistory } from "./request-history.js";
import { preserveFaucetOwnership } from "./faucet-asks.js";
import { FAUCET_WELCOME_KEY } from "./wallet-metadata.js";

const REQUESTS_KEY = "shielded_csv_requests";
const readJson = (storage, key, fallback) => {
  const raw = storage.getItem(key);
  if (raw === null) return fallback;
  return JSON.parse(raw);
};

// Faucet transitions need the committed outcome, not a request-history
// preview. The bound transaction also rejects an old wallet's late reply.
export function createFaucetHistory({ storage, changed = () => {}, welcomeChanged = () => {} }) {
  const read = () => readJson(storage, REQUESTS_KEY, []);
  return {
    token: storage.token,
    read,
    current() { try { read(); return true; } catch { return false; } },
    welcome(address) {
      const saved = readJson(storage, FAUCET_WELCOME_KEY, null);
      return saved?.address === address ? saved.created : null;
    },
    update(change) {
      return storage.transact((view) => {
        const previous = readJson(view, REQUESTS_KEY, []);
        const result = change(preserveFaucetOwnership(previous));
        // The stamp belongs to the bound wallet, not the editable contact
        // book. Save it before deleting the ask so either failed write can
        // be retried without losing provenance or changing its timestamp.
        if (result.welcome) {
          const saved = readJson(view, FAUCET_WELCOME_KEY, null);
          const { address, created } = result.welcome;
          const next = { address, created: saved?.address === address ? saved.created ?? created : created };
          if (JSON.stringify(saved) !== JSON.stringify(next)) view.setItem(FAUCET_WELCOME_KEY, JSON.stringify(next));
          welcomeChanged(next);
        }
        const next = keepRequestHistory(preserveFaucetOwnership(result.rows));
        if (JSON.stringify(previous) !== JSON.stringify(next)) view.setItem(REQUESTS_KEY, JSON.stringify(next));
        changed(next);
        return result.value;
      });
    },
  };
}
