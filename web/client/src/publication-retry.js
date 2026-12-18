// Retry policy is browser metadata, separate from the signed wallet keyfile.
// A permanent refusal applies to one pending key at one pinned publisher.
// The publisher is the effective one, as the network identity sees it: under
// validator sequencing the validator is the publisher, so a `publisher_key`
// left out and one naming the validator are the same network and keep the
// same pause; under L1 sequencing the validator key is no part of it.
const PREFIX = "shielded_csv_publication_pause:";
const MESSAGE = "This network's publisher needs durable storage. Your signed publication is saved and automatic publication retries are paused. Contact the network operator, then retry this publication.";

export function createPublicationRetries({ storage, network, changed = () => {} }) {
  const unsaved = new Set();
  const sequenced = network.sequencing === "validator";
  const pinned = [
    network.chain, network.publisher,
    (sequenced ? network.validator : network.publisher_key) ?? null,
    sequenced ? network.validator ?? null : null,
    sequenced ? "validator" : "l1",
  ];
  const key = (w) => {
    // A pending sigil can finalize a mint or receipt without sending a coin.
    // Its saved nullifier, rather than transfer history, identifies the pause.
    const nullifier = w.pending_nullifier();
    return nullifier ? PREFIX + JSON.stringify([w.identity(), ...pinned, nullifier]) : null;
  };
  const read = (id) => {
    if (!id) return false;
    if (unsaved.has(id)) return true;
    try { return storage.getItem(id) === "persistence-required"; } catch { return false; }
  };
  const remove = (id) => {
    if (!id) return;
    unsaved.delete(id);
    try { storage.removeItem(id); } catch {}
    changed();
  };
  const cleanup = (w, current) => {
    // Remove obsolete pauses for this wallet and network, including after ratchet.
    const scope = [w.identity(), ...pinned];
    const ids = new Set(unsaved);
    try { for (let i = 0; i < storage.length; i++) ids.add(storage.key(i)); } catch {}
    for (const id of ids) {
      if (!id?.startsWith(PREFIX) || id === current) continue;
      try {
        const parts = JSON.parse(id.slice(PREFIX.length));
        if (scope.every((value, i) => (value ?? null) === parts[i])) remove(id);
      } catch {}
    }
  };
  return {
    record(w, error) {
      if (error?.publisherCode !== "PersistenceRequired") return false;
      const id = key(w);
      if (!id) return false;
      unsaved.add(id);
      try {
        storage.setItem(id, "persistence-required");
        unsaved.delete(id);
      } catch {}
      changed();
      return true;
    },
    failure(w) {
      const id = key(w);
      cleanup(w, id);
      if (!read(id)) return null;
      if (w.holds_receipt()) {
        remove(id);
        return null;
      }
      return MESSAGE + (unsaved.has(id) ? " This browser could not save the retry pause; keep this tab open." : "");
    },
    clear(w) { remove(key(w)); },
  };
}
