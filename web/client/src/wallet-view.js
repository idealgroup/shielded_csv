// A view token: which wallet a screen's data was read from. Every listing of
// the wallet (`getHistory`, the contacts, `recipient`, the withdrawals'
// status, the backup words, a prepared handoff) comes with the token of the
// turn that read it, and every action on what such a listing shows takes
// that token and runs only while the wallet is still the one it names
// (`bound` in wallet-driver.js), checked in the wallet's own turn, after its
// lock has reconciled and reopened the keyfile. Anything else is refused
// with one error (`walletChanged`), before anything is read or sent.
//
// A token names the wallet three ways, each of which a replacement changes:
// its identity (the seed's), its instance (the keyfile copy's: a restore or
// an import of the same seed, even of the same file, makes a new one), and
// the generation of its browser metadata, which binds the app data the
// screen reads and writes. Views treat it as opaque: they keep it with what
// they show and pass it back, and compare two with `sameView`.

export const WALLET_CHANGED = "Wallet changed; retry with the current wallet";

// The one refusal of a call whose view is no longer the wallet's.
export function walletChanged() {
  return Object.assign(new Error(WALLET_CHANGED), { walletChanged: true });
}

// Tokens are interned, so two reads of one wallet give one object, which a
// screen can keep and compare as it is.
const interned = new Map();

// The token for the wallet `identity` and `instance` at metadata
// `generation` (null while its metadata is unbound).
export function makeView(identity, instance, generation) {
  const key = JSON.stringify([identity, instance, generation]);
  let view = interned.get(key);
  if (!view) {
    view = Object.freeze({ identity, instance, generation });
    interned.set(key, view);
  }
  return view;
}

// Whether `value` is a token: one minted here, or one kept (the cached view
// the app shows before the wallet opens) and read back.
export function isView(value) {
  return value !== null && typeof value === "object"
    && typeof value.identity === "string" && value.identity !== ""
    && typeof value.instance === "string" && value.instance !== ""
    && (value.generation === null || Number.isSafeInteger(value.generation));
}

// `value` as a token, or a TypeError: an action with no view, or with
// something else in its place, is a mistake in the caller, never a call to
// whichever wallet is open.
export function requireView(value) {
  if (!isView(value)) throw new TypeError("A wallet view is required");
  return makeView(value.identity, value.instance, value.generation);
}

// A token read back from storage, or null where it is none.
export function keptView(value) {
  return isView(value) ? makeView(value.identity, value.instance, value.generation) : null;
}

export function sameView(a, b) {
  return isView(a) && isView(b) && a.identity === b.identity && a.instance === b.instance && a.generation === b.generation;
}

// The identity of the wallet `view` names: what this browser keeps a
// wallet's withdrawal tokens under, which every copy of its seed shares.
export function ownerOf(view) {
  return requireView(view).identity;
}
