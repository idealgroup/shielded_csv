// These values belong to a wallet, not to the browser origin. Flat keys from
// older builds have no reliable owner and are never read into a namespace.
export const FAUCET_WELCOME_KEY = "glass_faucet_welcome";
export const WALLET_METADATA_KEYS = Object.freeze([
  "glass_queued", "glass_requests", "glass_payees", "glass_shown_request", FAUCET_WELCOME_KEY,
]);
// Contacts, their requests and this wallet's card now live in the wallet
// (keyfile and backup). What older builds kept for them here is dropped,
// flat or in any wallet's namespace, and never read.
export const RETIRED_METADATA_KEYS = Object.freeze([
  "glass_requested", "glass_dismissed", "glass_contact_card", "glass_contacts",
]);
const owned = new Set(WALLET_METADATA_KEYS);
const PREFIX = "glass_wallet_metadata:v1:";

// Activation, cleanup and mutations run under the SDK's wallet lock. The registry keeps
// the last owner even when recording its replacement fails, so a reload can
// resume cleanup. Its generation also invalidates bindings in other tabs.
export function createWalletMetadata({ storage, scope, transact = null }) {
  const registryKey = PREFIX + "registry:" + JSON.stringify(scope);
  const physicalKey = (owner, key) => PREFIX + JSON.stringify([scope, owner, key]);
  let identity = null;
  let generation = null;
  let revision = 0;
  const legacy = new Set([...WALLET_METADATA_KEYS, ...RETIRED_METADATA_KEYS]);
  const listeners = new Set();
  const notify = () => {
    for (const listener of listeners) {
      // A UI listener must not turn a successful wallet open into a failure.
      try { listener(identity); } catch {}
    }
  };
  const readRegistry = () => {
    const raw = storage.getItem(registryKey);
    if (raw === null) return null;
    const saved = JSON.parse(raw);
    if (!saved || typeof saved.owner !== "string" || !saved.owner ||
        !Number.isSafeInteger(saved.generation) || saved.generation < 1 ||
        !Array.isArray(saved.retired) || saved.retired.some(owner => typeof owner !== "string" || !owner)) {
      throw new Error("Saved wallet metadata registry could not be read");
    }
    return saved;
  };
  const saveRegistry = registry => storage.setItem(registryKey, JSON.stringify(registry));
  const adopt = registry => {
    if (generation !== registry.generation) { generation = registry.generation; revision++; }
  };
  const reconcile = () => {
    let registry = readRegistry();
    if (!registry) {
      registry = { owner: identity, generation: 1, retired: [] };
      saveRegistry(registry);
    } else if (registry.owner !== identity) {
      registry = {
        owner: identity, generation: registry.generation + 1,
        retired: [...new Set([...registry.retired, registry.owner])],
      };
      // Do not adopt this generation or delete old data unless the transition
      // is durable. The previous registry is sufficient to retry after reload.
      saveRegistry(registry);
    }
    adopt(registry);
    return registry;
  };
  const clearRetired = registry => {
    const failures = [];
    const pending = [];
    for (const owner of registry.retired) {
      let failed = false;
      for (const key of [...WALLET_METADATA_KEYS, ...RETIRED_METADATA_KEYS]) {
        try { storage.removeItem(physicalKey(owner, key)); }
        catch (error) { failed = true; failures.push(error); }
      }
      if (failed) pending.push(owner);
    }
    let unblocked = false;
    if (pending.length !== registry.retired.length) {
      // Keep a returning owner quarantined until this update succeeds. A tab
      // then reads the shared result rather than retaining a local tombstone.
      try {
        saveRegistry({ ...registry, retired: pending });
        unblocked = registry.retired.includes(identity) && !pending.includes(identity);
      } catch (error) { failures.push(error); }
    }
    return { failures, unblocked };
  };
  const cleanup = () => {
    const failures = [];
    for (const key of legacy) {
      try { storage.removeItem(key); legacy.delete(key); }
      catch (error) { failures.push(error); }
    }
    if (identity !== null) {
      try { failures.push(...clearRetired(reconcile()).failures); }
      catch (error) { failures.push(error); }
      for (const key of RETIRED_METADATA_KEYS) {
        try { storage.removeItem(physicalKey(identity, key)); }
        catch (error) { failures.push(error); }
      }
    }
    // A successful read can recover UI hydration even when it required no
    // write. Revision changes only for an actual owner/generation transition.
    notify();
    return { failures, retry: cleanup };
  };
  const assertKey = key => { if (!owned.has(key)) throw new Error("Not a wallet metadata key"); };
  const bind = (owner = identity) => {
    const boundRevision = revision;
    const boundGeneration = generation;
    const current = () => {
      if (owner !== identity || boundRevision !== revision) throw new Error("Wallet changed; retry with the current wallet");
      if (owner === null) return;
      const registry = readRegistry();
      if (!registry || boundGeneration === null || registry.owner !== owner || registry.generation !== boundGeneration) {
        throw new Error("Wallet metadata changed or is awaiting activation; retry with the current wallet");
      }
      if (registry.retired.includes(owner)) throw new Error("Previous wallet metadata is awaiting cleanup");
    };
    let writing = false;
    const writable = () => {
      current();
      if (owner === null) throw new Error("Wallet metadata is still loading");
      if (transact && !writing) throw new Error("Wallet metadata writes require a transaction");
    };
    const view = {
      token: JSON.stringify([scope, owner, boundGeneration]),
      getItem(key) { assertKey(key); current(); return owner === null ? null : storage.getItem(physicalKey(owner, key)); },
      setItem(key, value) { assertKey(key); writable(); storage.setItem(physicalKey(owner, key), value); },
      removeItem(key) { assertKey(key); writable(); storage.removeItem(physicalKey(owner, key)); },
      // Capture the binding before queuing, then validate it after the SDK
      // acquires the shared lock and reloads the wallet. The synchronous
      // callback keeps validation, read/modify/write and cleanup indivisible.
      transact(change) {
        const apply = () => {
          current();
          writing = true;
          try { return change(view); }
          finally { writing = false; }
        };
        return transact ? transact(apply) : Promise.resolve().then(apply);
      },
    };
    return view;
  };
  return {
    get identity() { return identity; },
    get revision() { return revision; },
    get generation() { return generation; },
    owns: key => owned.has(key),
    isCurrent: owner => owner !== null && owner === identity,
    bind,
    getItem: key => bind().getItem(key),
    setItem: (key, value) => bind().setItem(key, value),
    removeItem: key => bind().removeItem(key),
    activate(owner) {
      if (typeof owner !== "string" || !owner) throw new Error("Wallet identity is required");
      const before = revision;
      if (owner !== identity) { identity = owner; generation = null; revision++; }
      let unblocked = false;
      try { ({ unblocked } = clearRetired(reconcile())); } catch {}
      if (revision !== before || unblocked) notify();
    },
    subscribe(listener) { listeners.add(listener); return () => listeners.delete(listener); },
    handlesStorageEvent(event, key) {
      return owned.has(key) && identity !== null && (event.key === null || event.key === registryKey || event.key === physicalKey(identity, key));
    },
    cleanup,
  };
}

// A row stays visible when its durable removal fails; the caller presents
// the error and an explicit retry rather than throwing from a click handler.
export async function removeSavedRequest(history, request, failed) {
  try {
    await history.update((list) => list.filter((entry) => entry.request !== request));
    return true;
  } catch (error) {
    failed(error);
    return false;
  }
}
