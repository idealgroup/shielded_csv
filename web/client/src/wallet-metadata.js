// These values belong to a wallet, not to the browser origin. Flat keys from
// older builds have no reliable owner and are never read into a namespace.
export const FAUCET_WELCOME_KEY = "glass_faucet_welcome";
export const WALLET_METADATA_KEYS = Object.freeze([
  "glass_lightning_pending", "glass_queued", "glass_requests", "glass_payees", "glass_hidden_requests", "glass_removed_gifts", "glass_shown_request", FAUCET_WELCOME_KEY, "glass_accept_cards",
]);
// Contacts, their requests and this wallet's card now live in the wallet
// (keyfile and backup). What older builds kept for them here is dropped,
// flat or in any wallet's namespace, and never read.
export const RETIRED_METADATA_KEYS = Object.freeze([
  "glass_requested", "glass_dismissed", "glass_contact_card", "glass_contacts",
]);
const ALL_METADATA_KEYS = [...WALLET_METADATA_KEYS, ...RETIRED_METADATA_KEYS];
const owned = new Set(WALLET_METADATA_KEYS);
const PREFIX = "glass_wallet_metadata:v1:";

// Every setting of `network` an earlier build could have kept this network's
// metadata under: those builds scoped it by the raw network.json fields,
// which can spell one network several ways. Under L1 sequencing `sequencing`
// may be left out or say "l1". Under validator sequencing the validator is
// the publisher, so `publisher_key` may be left out or name the validator.
// The spelling `network` itself uses comes first: where two spellings hold
// a value for one key, `createWalletMetadata` keeps the first's. Only the
// keys served now can be named, so entries saved under an L1 validator key
// that has since been rotated away are not found.
export function formerNetworkScopes(network) {
  const sequenced = network.sequencing === "validator";
  const publishers = sequenced ? [undefined, network.validator] : [network.publisher_key];
  const modes = sequenced ? ["validator"] : [undefined, "l1"];
  const spelled = [network.chain, network.publisher_key, network.validator, network.sequencing];
  const all = [spelled, ...publishers.flatMap(publisher => modes.map(mode => [network.chain, publisher, network.validator, mode]))];
  const seen = new Set();
  return all.filter(scope => { const text = JSON.stringify(scope); return !seen.has(text) && seen.add(text); });
}

// Activation, cleanup and mutations run under the SDK's wallet lock. The registry keeps
// the last owner even when recording its replacement fails, so a reload can
// resume cleanup. Its generation also invalidates bindings in other tabs.
//
// `scope` names the network the metadata belongs to. The app passes none
// here and gives the protocol network identity with the first `activate`,
// once the wasm that derives it has loaded: a rotated L1 validator key then
// keeps the scope, and networks that differ in anything their identity
// covers (the DA marker, say) never share one. Until a scope is known there
// is no owner either, so nothing is read or written.
export function createWalletMetadata({ storage, scope = null, formerScopes = [], transact = null }) {
  const registryKeyOf = of => PREFIX + "registry:" + JSON.stringify(of);
  const physicalKeyOf = (of, owner, key) => PREFIX + JSON.stringify([of, owner, key]);
  const registryKey = () => registryKeyOf(scope);
  const physicalKey = (owner, key) => physicalKeyOf(scope, owner, key);
  let identity = null;
  let generation = null;
  let revision = 0;
  let moved = false;
  const legacy = new Set(ALL_METADATA_KEYS);
  const listeners = new Set();
  const notify = () => {
    for (const listener of listeners) {
      // A UI listener must not turn a successful wallet open into a failure.
      try { listener(identity); } catch {}
    }
  };
  const same = (one, other) => JSON.stringify(one) === JSON.stringify(other);
  const parseRegistry = saved => {
    if (!saved || typeof saved.owner !== "string" || !saved.owner ||
        !Number.isSafeInteger(saved.generation) || saved.generation < 1 ||
        !Array.isArray(saved.retired) || saved.retired.some(owner => typeof owner !== "string" || !owner) ||
        (saved.moving !== undefined && !Array.isArray(saved.moving))) {
      throw new Error("Saved wallet metadata registry could not be read");
    }
    return saved;
  };
  const readRegistry = () => {
    const raw = storage.getItem(registryKey());
    return raw === null ? null : parseRegistry(JSON.parse(raw));
  };
  // What a former scope's registry key holds: nothing, the registry an
  // earlier build kept, or the marker (`MOVED`) this build put in its place.
  const MOVED = JSON.stringify({ moved: true });
  const readFormer = former => {
    const raw = storage.getItem(registryKeyOf(former));
    if (raw === null) return null;
    // Content that is no registry belongs to no wallet this build can name:
    // it is neither taken nor closed, and holds up nothing here.
    try {
      const saved = JSON.parse(raw);
      return saved?.moved === true ? { moved: true } : parseRegistry(saved);
    } catch { return { unreadable: true }; }
  };
  // Replace a former registry by the marker. Deletions it still owed come
  // first, since the marker drops its record of them; `also` names an owner
  // being deleted with it.
  const closeFormer = (former, saved, also = []) => {
    for (const gone of new Set([...saved.retired, ...also])) {
      for (const key of ALL_METADATA_KEYS) storage.removeItem(physicalKeyOf(former, gone, key));
    }
    for (const key of RETIRED_METADATA_KEYS) storage.removeItem(physicalKeyOf(former, saved.owner, key));
    storage.setItem(registryKeyOf(former), MOVED);
  };
  const saveRegistry = registry => storage.setItem(registryKey(), JSON.stringify(registry));
  const adopt = registry => {
    if (generation !== registry.generation) { generation = registry.generation; revision++; }
  };
  // Move one stored value, never dropping it. A store too full to hold it
  // twice has the source removed first and put back if the write still
  // fails; only a tab killed between those two calls could lose the value.
  const move = (from, to) => {
    const value = storage.getItem(from);
    if (value === null) return;
    if (storage.getItem(to) === null) {
      try { storage.setItem(to, value); }
      catch (error) {
        storage.removeItem(from);
        try { storage.setItem(to, value); }
        catch { storage.setItem(from, value); throw error; }
        return;
      }
    }
    storage.removeItem(from);
  };
  // Take over the entries an earlier build kept for the active wallet under
  // the raw spellings of this network's settings (`formerScopes`). Every
  // activation looks, so a former registry is taken whenever its own wallet
  // opens here, whether or not another wallet opened first.
  //
  // - Only registries the active wallet owns are taken. Those scopes left
  //   out what tells networks apart (the DA marker), so a registry of
  //   another owner may be another network's wallet: it stays as it is until
  //   its own wallet opens. A wallet still awaiting deletion here waits
  //   until that is done, so that the deletion cannot remove what moved.
  // - The registry here is saved first, listing the taken scopes as
  //   `moving`: the record of an unfinished move. It is made before a former
  //   scope is touched and kept under this scope, so later settings naming
  //   other former scopes (a rotated L1 validator key) cannot lose track of
  //   it. Nothing is read or written here while it stands, and any
  //   activation finishes it (`finishMove`), for whichever wallet it names.
  // - Deletions a listed scope still owed come next: entries of its retired
  //   owners are removed there, so an owner awaiting deletion never moves.
  // - The scope's registry is then replaced by a marker, which stays for
  //   good. A tab still running an earlier build cannot read it as a
  //   registry, so its metadata reads and writes fail until it reloads: it
  //   can neither save entries where this build no longer looks nor change
  //   what is moving. A scope that tab gave to another wallet in the
  //   meantime is left out of the move.
  // - The entries move one key at a time, so the store never holds more than
  //   one value twice, and the registry is saved again without `moving`.
  //   A value already here is kept: with several spellings each holding
  //   entries of the wallet, a key keeps the value of the first, in
  //   `formerScopes` order, that holds one.
  // - When another wallet is the one opening, `reconcile` retires the moved
  //   wallet as it would any previous owner once its move is finished, so
  //   its half-moved entries are deleted and cannot return with it.
  // - A former scope holding no registry gets the marker too. Otherwise a
  //   tab of an earlier build could start a registry there and save entries
  //   unseen here. A failed write is tried again on each activation; should
  //   such a tab start a registry first, it is taken like any other.
  const others = () => formerScopes.filter(former => !same(former, scope));
  const finishMove = ({ owner, generation, retired, moving }) => {
    const sources = [];
    for (const former of moving) {
      const saved = readFormer(former);
      if (!saved || (!saved.moved && saved.owner !== owner)) continue;
      if (!saved.moved) closeFormer(former, saved);
      sources.push(former);
    }
    for (const key of WALLET_METADATA_KEYS) {
      for (const former of sources) move(physicalKeyOf(former, owner, key), physicalKey(owner, key));
    }
    const registry = { owner, generation, retired };
    saveRegistry(registry);
    // The values under this scope changed without a new owner or generation.
    // Listeners are told so that they reread them; bindings stay valid, or
    // the action whose activation made the move would be refused.
    moved = true;
    return registry;
  };
  const adoptFormer = registry => {
    const moving = [];
    for (const former of others()) {
      // A former registry that cannot be read is no reason to fail here.
      try {
        const saved = readFormer(former);
        if (!saved) storage.setItem(registryKeyOf(former), MOVED);
        else if (!saved.moved && saved.owner === identity) moving.push(former);
      } catch {}
    }
    if (!moving.length || registry.retired.includes(identity)) return registry;
    saveRegistry({ ...registry, moving });
    return finishMove({ ...registry, moving });
  };
  const clearRetired = registry => {
    const failures = [];
    const pending = [];
    for (const owner of registry.retired) {
      let failed = false;
      for (const key of ALL_METADATA_KEYS) {
        try { storage.removeItem(physicalKey(owner, key)); }
        catch (error) { failed = true; failures.push(error); }
      }
      // A former registry this owner still holds (see `adoptFormer`) goes
      // with it, or the owner's return would bring those entries back.
      for (const former of others()) {
        try {
          const saved = readFormer(former);
          if (!saved || saved.moved || saved.owner !== owner) continue;
          closeFormer(former, saved, [owner]);
        } catch (error) { failed = true; failures.push(error); }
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
  // Owed deletions run before a move is finished or recorded: they need no
  // room and may free what the move needs.
  const reconcile = () => {
    const failures = [];
    let unblocked = false;
    const clear = registry => {
      const cleared = clearRetired(registry);
      failures.push(...cleared.failures);
      unblocked ||= cleared.unblocked;
      return readRegistry();
    };
    let registry = readRegistry();
    if (registry?.moving) registry = finishMove(clear(registry));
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
    registry = adoptFormer(clear(registry));
    adopt(registry);
    return { failures, unblocked };
  };
  const cleanup = () => {
    const failures = [];
    for (const key of legacy) {
      try { storage.removeItem(key); legacy.delete(key); }
      catch (error) { failures.push(error); }
    }
    if (identity !== null) {
      try { failures.push(...reconcile().failures); }
      catch (error) { failures.push(error); }
      for (const key of RETIRED_METADATA_KEYS) {
        try { storage.removeItem(physicalKey(identity, key)); }
        catch (error) { failures.push(error); }
      }
    }
    // A successful read can recover UI hydration even when it required no
    // write. Revision changes only for an actual owner/generation transition.
    moved = false;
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
      if (!registry || registry.moving || boundGeneration === null || registry.owner !== owner || registry.generation !== boundGeneration) {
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
    // `turn`, in a transaction for a wallet view: what the SDK lets the
    // change read of that wallet in the same turn (`transact` below).
    const held = (change, turn) => {
      current();
      writing = true;
      try { return change(view, turn); }
      finally { writing = false; }
    };
    const view = {
      token: JSON.stringify([scope, owner, boundGeneration]),
      getItem(key) { assertKey(key); current(); return owner === null ? null : storage.getItem(physicalKey(owner, key)); },
      setItem(key, value) { assertKey(key); writable(); storage.setItem(physicalKey(owner, key), value); },
      removeItem(key) { assertKey(key); writable(); storage.removeItem(physicalKey(owner, key)); },
      // Capture the binding before queuing, then validate it after the SDK
      // acquires the shared lock and reloads the wallet. The synchronous
      // callback keeps validation, read/modify/write and cleanup indivisible.
      // `wallet`, when given, is the wallet view token (wallet-view.js) the
      // change is for: the SDK runs it only while that wallet is still the
      // one open, as it runs any bound call, and hands the change what it
      // may read of that wallet in the same turn (`change(view, turn)`).
      transact(change, wallet = null) {
        return transact ? transact((turn) => held(change, turn), wallet) : Promise.resolve().then(() => held(change));
      },
      // The same change for a caller that already holds the SDK lock.
      held,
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
    // `network`, when given, is the scope from here on (see above).
    activate(owner, network = scope) {
      if (typeof owner !== "string" || !owner) throw new Error("Wallet identity is required");
      if (network === null || network === undefined) throw new Error("Wallet network is required");
      const before = revision;
      if (owner !== identity || !same(network, scope)) {
        identity = owner; scope = network; generation = null; revision++;
      }
      let unblocked = false;
      // The generation is known only from a registry read in this
      // activation: one that fails leaves none (null), not the one cached
      // from an earlier read, which another tab may have moved on from and
      // back (another wallet installed and this one restored). A view token
      // minted under the cached one must not pass then (`bound`).
      try { ({ unblocked } = reconcile()); } catch { generation = null; }
      if (revision !== before || unblocked || moved) { moved = false; notify(); }
    },
    // Tell the listeners that values changed under them, as a merged restore does.
    refresh: notify,
    subscribe(listener) { listeners.add(listener); return () => listeners.delete(listener); },
    handlesStorageEvent(event, key) {
      return owned.has(key) && identity !== null && (event.key === null || event.key === registryKey() || event.key === physicalKey(identity, key));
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
