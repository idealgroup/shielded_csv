// The private Google sign-in's page at /private/ (docs/wallet.md, Faucet).
// It has two jobs and shows nothing in either.
//
// Opened by Google's redirect, with the ID token in the URL fragment, which
// no server sees: hand the fragment to the wallet app and go there at once.
// The app proves the sign-in in the background while the wallet stays in
// view.
//
// Opened by the wallet app in a hidden frame: be its prover (prover.js),
// loaded only then, since it is several megabytes.

// Where the fragment waits for the app, for the moment of the navigation.
export const RETURNED = "glass_private_return";

if (window.top === window) {
  const fragment = location.hash.slice(1);
  history.replaceState(null, "", location.pathname);
  if (fragment) sessionStorage.setItem(RETURNED, fragment);
  location.replace("/?faucet=proving");
} else {
  import("./prover.js");
}
