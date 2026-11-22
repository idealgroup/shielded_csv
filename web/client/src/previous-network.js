// Which revision of a previous network's stored wallet the user has agreed
// to remove. A keyfile is rewritten on every wallet step, and a tab still
// running the build of that network can save a newer one, holding pending
// signed payments, after the user saved the file or was shown the warning.
// Removal is therefore tied to one exact keyfile: the one last saved, or,
// when none was saved, the one stored when the user asked to remove it.
// Anything else stored by the time the removal holds the wallet lock is a
// revision the user has neither saved nor agreed to lose. A saved file that
// has fallen behind stays behind until the newer keyfile is saved: asking
// again does not stand in for saving it.
const CHANGED = "This wallet has changed. Save it again, then remove it.";

export function removalGuard() {
  // The keyfile last saved as a file, and the one agreed for removal: the
  // stored text of each, compared whole.
  let saved = null;
  let agreed = null;
  const refuse = () => {
    agreed = null;
    throw new Error(CHANGED);
  };
  return {
    // A file of `keyfile` was handed to the user.
    saved(keyfile) {
      saved = keyfile;
      agreed = null;
    },
    // The user asks to remove the wallet, `keyfile` being stored now: the
    // warning is shown only for the revision they saved, if they saved one.
    ask(keyfile) {
      if (saved !== null && saved !== keyfile) refuse();
      agreed = keyfile;
    },
    // Under the wallet lock, right before removal.
    check(keyfile) {
      if ((saved !== null && saved !== keyfile) || agreed === null || agreed !== keyfile) refuse();
    },
    // A newer keyfile than the one in hand turned up: nothing is agreed.
    changed: refuse,
  };
}
