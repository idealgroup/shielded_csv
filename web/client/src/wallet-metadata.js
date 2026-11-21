// These values belong to a wallet, not to the browser origin. Flat keys from
// older builds have no reliable owner and are never read into a namespace.
export const FAUCET_WELCOME_KEY = "glass_faucet_welcome";
export const HOST_INVITE_KEY = "glass_x_host_invite";
export const TIP_BATCH_KEY = "glass_x_tip_batch";
export const WALLET_METADATA_KEYS = Object.freeze([
  "glass_queued", "glass_requests", "glass_requested", "glass_dismissed",
  "glass_contact_card", "glass_shown_request", FAUCET_WELCOME_KEY, "glass_x_handle",
  "glass_x_owed", "glass_x_profiles", "glass_x_restore", "glass_x_couriers", TIP_BATCH_KEY, HOST_INVITE_KEY,
]);
const owned = new Set(WALLET_METADATA_KEYS);
const PREFIX = "glass_wallet_metadata:v1:";

// Activation, cleanup and mutations run under the SDK's wallet lock. The registry keeps
// the last owner even when recording its replacement fails, so a reload can
// resume cleanup. Its generation also invalidates bindings in other tabs.
//
// `epoch` counts, in this tab's memory alone, the wallet sessions it has
// seen: it turns over whenever the wallet open here is installed (`activate`
// with `installed`: opened, created, restored), replaced by another
// identity, or found replaced by another tab, and for nothing else. Another
// tab's replacement shows as an install marker (`marker`) other than the
// one this tab last read: the caller keeps it beside the keyfile, writes it
// with every install (and nothing else), and reads it with the keyfile in
// every turn (client-wallet.js, `INSTALL_KEY`). So a session does not depend
// on a registry write succeeding: a switch whose record could not be saved
// still turns the epoch over, and the record written once storage recovers,
// for the wallet open throughout, does not. A registry generation of the
// wallet open other than the known one adopted (`recorded`) means another
// identity was recorded in between, and turns the epoch over too; this
// build's installs change the marker as well, so it only adds the
// replacements a tab writing no marker recorded. A generation going from
// unknown to known is not one.
export function createWalletMetadata({ storage, scope, transact = null }) {
  const registryKey = PREFIX + "registry:" + JSON.stringify(scope);
  const physicalKey = (owner, key) => PREFIX + JSON.stringify([scope, owner, key]);
  let identity = null;
  let generation = null;
  let revision = 0;
  let epoch = 0;
  // The install marker as this tab last read it: a string, or `null` for
  // none (a wallet stored before markers, until it is next installed).
  let install = null;
  const legacy = new Set(WALLET_METADATA_KEYS);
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
  let recorded = false;
  const adopt = registry => {
    if (generation !== registry.generation) {
      if (generation !== null) recorded = true;
      generation = registry.generation; revision++;
    }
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
      for (const key of WALLET_METADATA_KEYS) {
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
      recorded = false;
      try { failures.push(...clearRetired(reconcile()).failures); }
      catch (error) { failures.push(error); }
      if (recorded) epoch++;
      recorded = false;
    }
    // A successful read can recover UI hydration even when it required no
    // write. Revision changes only for an actual owner/generation transition.
    notify();
    return { failures, retry: cleanup };
  };
  const assertKey = key => { if (!owned.has(key)) throw new Error("Not a wallet metadata key"); };
  // `boundEpoch`: the session the binding belongs to, the current one by
  // default; a fresh binding for an earlier session is refused throughout.
  const bind = (owner = identity, boundEpoch = epoch) => {
    const boundRevision = revision;
    const boundGeneration = generation;
    const current = () => {
      if (owner !== identity || boundRevision !== revision || boundEpoch !== epoch) throw new Error("Wallet changed; retry with the current wallet");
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
      // The public identity and session (`epoch`) this binding was made
      // for: work begun under it names them, and the wallet's turn refuses
      // it once either differs (client-wallet.js, `names`). The registry
      // generation guards this binding's own reads and writes.
      owner,
      epoch: boundEpoch,
      generation: boundGeneration,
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
    get epoch() { return epoch; },
    owns: key => owned.has(key),
    isCurrent: owner => owner !== null && owner === identity,
    bind,
    // What a page navigation can carry of the session open now (public
    // values only), `{ owner, install }`, and whether the session open after
    // the navigation is still that wallet with nothing installed in between,
    // in any tab: the same identity under the same install marker. A mark
    // without a marker (`install` missing) is no wallet's.
    mark: () => ({ owner: identity, install }),
    sameAs(mark) {
      if (identity === null || mark?.owner !== identity) return false;
      return (mark.install === null || typeof mark.install === "string") && mark.install === install;
    },
    getItem: key => bind().getItem(key),
    setItem: (key, value) => bind().setItem(key, value),
    removeItem: key => bind().removeItem(key),
    // `installed`: the wallet was opened, created or restored here, a new
    // session even where its identity is the one open before. `marker`: the
    // install marker read with the keyfile in this turn (omitted: not read,
    // and so unchanged); another than the last one read is another tab's
    // install, a new session too. Each activation begins one at most.
    activate(owner, { installed = false, marker } = {}) {
      if (typeof owner !== "string" || !owner) throw new Error("Wallet identity is required");
      const before = revision;
      const beforeEpoch = epoch;
      const switched = owner !== identity;
      const reinstalled = installed || (marker !== undefined && marker !== install);
      if (marker !== undefined) install = marker;
      if (switched) { identity = owner; generation = null; revision++; }
      // Bindings of the session before are retired with it.
      if (reinstalled && !switched) revision++;
      let unblocked = false;
      recorded = false;
      try { ({ unblocked } = clearRetired(reconcile())); } catch {}
      if (switched || reinstalled || recorded) epoch++;
      recorded = false;
      if (revision !== before || epoch !== beforeEpoch || unblocked) notify();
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
