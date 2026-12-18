// The wallet's Web Lock, which every tab of the origin takes for each call
// into the wallet (client-wallet.js, `locked`).
//
// A hidden tab can be frozen by the browser at any moment (Android freezes
// background tabs): no script runs in it, so a lock it holds, or is handed
// while frozen, stays held until the tab is shown again, and every other
// tab waits, a payment link opened from another app included. Nothing in
// the frozen tab (a timer, a timeout) can let go of it. So a hidden tab
// neither asks for the lock nor stays in line for it, except for a call
// that must finish (`urgent`: a payment under way). Its other calls wait
// until the tab is shown again, and one already waiting for the lock gives
// up its place (the request's `signal`) as the tab is hidden, and asks again
// once shown: such a call is delayed, never dropped. A call that already
// holds the lock runs on; that is the one case a frozen tab can still hold
// it in.
//
// The tab on screen that has waited `noticeMs` for the lock is told
// (`busy`, `subscribe`), so the app can say the wallet is busy in another
// tab rather than look stuck. The calls of one tab run one at a time
// (wallet-driver.js, `serialized`), and one standing aside asks again only
// once those that went past it have finished, so a wait is for another
// tab's call.

export const WALLET_LOCK = "shielded-csv-wallet";
// Long enough that another tab's call over the network does not raise it,
// short enough that a frozen tab is named before the user gives up.
export const BUSY_NOTICE_MS = 4000;

export function createWalletLock({
  locks, document, name = WALLET_LOCK, noticeMs = BUSY_NOTICE_MS,
  setTimeout = globalThis.setTimeout, clearTimeout = globalThis.clearTimeout,
}) {
  const listening = typeof document?.addEventListener === "function";
  // Without visibility events a tab is taken to be always shown.
  const hidden = () => listening && document.visibilityState === "hidden";
  // How many calls here have waited for the lock past `noticeMs`.
  let waits = 0;
  const listeners = new Set();
  const told = (by) => {
    const before = waits > 0;
    waits += by;
    if (before === waits > 0) return;
    for (const listener of listeners) {
      try { listener(waits > 0); } catch {}
    }
  };

  // Resolves once the tab is shown.
  function whenVisible() {
    if (!hidden()) return Promise.resolve();
    return new Promise((resolve) => {
      const shown = () => {
        if (hidden()) return;
        document.removeEventListener("visibilitychange", shown);
        resolve();
      };
      document.addEventListener("visibilitychange", shown);
    });
  }

  // One request for the lock. Resolves with `{ value }` once `body` has run
  // holding it, or `{ retry: true }` where the tab was hidden before it was
  // granted and the request was withdrawn.
  function once(body, urgent) {
    let granted = false;
    let counted = false;
    const controller = urgent || !listening ? null : new AbortController();
    const hide = () => {
      if (!granted && hidden()) controller.abort();
    };
    const timer = setTimeout(() => {
      if (granted) return;
      counted = true;
      told(1);
    }, noticeMs);
    const settle = () => {
      clearTimeout(timer);
      if (counted) {
        counted = false;
        told(-1);
      }
      if (controller) document.removeEventListener("visibilitychange", hide);
    };
    const run = (lock) => {
      granted = true;
      settle();
      return body(lock);
    };
    if (controller) {
      document.addEventListener("visibilitychange", hide);
      hide();
    }
    const pending = controller ? locks.request(name, { signal: controller.signal }, run) : locks.request(name, run);
    return pending.then(
      (value) => ({ value }),
      (error) => {
        settle();
        if (!granted && controller?.signal.aborted) return { retry: true };
        throw error;
      },
    );
  }

  // Run `body` holding the lock. `urgent`: a call that must finish, which
  // asks for the lock and stays in line for it even while the tab is hidden.
  // Asked at once where it can be, so calls keep the order they were made in.
  // Any other call stands aside while the tab is hidden, until it is shown,
  // or until the promise `standAside(whenVisible)` returns resolves, where
  // the caller passes one (wallet-driver.js lets an urgent call past it).
  function request(body, options) {
    const urgent = options?.urgent === true;
    if (!locks) return body();
    const aside = typeof options?.standAside === "function" ? () => options.standAside(whenVisible) : whenVisible;
    const ask = () => once(body, urgent).then((outcome) => (outcome.retry ? aside().then(ask) : outcome.value));
    return urgent || !hidden() ? ask() : aside().then(ask);
  }

  return {
    request,
    hidden,
    whenVisible,
    // Whether a call here has waited past `noticeMs` and is waiting still.
    busy: () => waits > 0,
    // `listener(busy)` each time that changes; returns the unsubscribe.
    subscribe(listener) {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
  };
}
