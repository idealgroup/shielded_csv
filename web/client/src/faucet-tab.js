import { FAUCET_PROVIDERS, isFaucetProvider } from "./faucet-providers.js";

const PROTOCOL = "glass-faucet-page-v1";
export const CALLBACK_KEY = "glass_faucet_page_callback";
const LOGIN_KEY = "glass_faucet_page_login";
export const callbackChannel = (id) => `${PROTOCOL}:${id}`;
const packet = (session, type, body = {}) => ({ protocol: PROTOCOL, session, type, ...body });
const matches = (data, session) => data?.protocol === PROTOCOL && data.session === session;

// State snapshots carry only presentation metadata. The ready faucet tab
// can separately ask for the chosen receiving address, never its full
// payment request, bearer token, wallet identity, keyfile or SDK methods.
// `tipsFull` says only whether the wallet links as many X handles as it
// can, so the page offers no link it would refuse; which accounts it
// links is never sent, since the faucet's operator also runs the tip
// service and would learn that two accounts are one wallet's. Of the
// faucet's own public status only its day and campaign go, for the pane to
// say when a repeating campaign's next window starts.
export function faucetPageState({ offers, asks = [], welcomed, busy, coordinationAvailable, claims, notice, tipsFull = false }) {
  const campaign = offers.status?.campaign;
  return {
    tipsFull: tipsFull === true,
    offers: { providers: offers.providers, welcome: offers.welcome, amounts: offers.amounts,
      status: offers.status ? { today: offers.status.today,
        campaign: campaign ? { start: campaign.start, days: campaign.days, repeat: campaign.repeat } : null } : null },
    asks: asks.map(({ provider, state, step, note, created, amount, recovery, auto, claim, refused }) =>
      ({ provider, state, step, note, created, amount, recovery, auto, claim, refused })),
    welcomed, busy, coordinationAvailable,
    claims: claims && { claimable: claims.claimable, first: claims.first, provider: claims.provider,
      enrolled: claims.enrolled, signable: claims.signable, tokens: claims.tokens, covered: claims.covered },
    notice: notice && { title: notice.title, description: notice.description, error: notice.error },
  };
}

// The wallet tab's own record of its faucet tab, so a reload of the wallet
// tab (a phone discarding it while the user is at the provider, say) can
// reattach to the faucet page still open and take the sign-in's result. It
// holds no secret: `{ scope, session, login, returned }`, the wallet scope it
// belongs to, the session id the wallet put in the page's fragment, the
// pending sign-in's public routing ids (`{ id, attempt, scope }` or null),
// and the id of the sign-in whose result this session saved (or null), so a
// lost acknowledgement can be repeated after a reload without saving the
// result twice.
export const TAB_KEY = "glass_faucet_tab";
function readTabRecord(storage, scope) {
  try {
    const saved = JSON.parse(storage.getItem(TAB_KEY));
    if (saved?.scope !== scope || typeof saved.session !== "string" || !saved.session) return null;
    const login = saved.login;
    const valid = login && typeof login.id === "string" && typeof login.attempt === "string" && typeof login.scope === "string";
    return { session: saved.session, login: valid ? { id: login.id, attempt: login.attempt, scope: login.scope } : null,
      returned: typeof saved.returned === "string" && saved.returned ? saved.returned : null };
  } catch { return null; }
}

// The sign-in this wallet scope sent to the faucet page and has not yet
// taken the result of, or null. While it is there the sign-in may still be
// going on in another tab, so the wallet's own reload does not end it.
export function pendingFaucetLogin(storage, scope) {
  return (storage && readTabRecord(storage, scope)?.login) ?? null;
}

// The wallet accepts a small set of faucet actions from the exact tab it
// opened at the configured origin. Opening happens synchronously in a tap.
// After a reload, that tab is known again by its session, which only the
// wallet and the page it opened have: the first packet from the faucet's
// origin carrying it names the window to adopt.
export function createFaucetTab({ url, faucet, scope = null, host = window, getState, onDestination, onAsk, onReturn, onError }) {
  const page = new URL(url, host.location.href);
  const api = new URL(faucet, host.location.href);
  let child = null, session = null, login = null, returning = false, returned = null, asking = false;
  let storage = null;
  try { storage = host.sessionStorage ?? null; } catch {}
  const restored = storage && readTabRecord(storage, scope);
  if (restored) ({ session, login, returned } = restored);
  let adoptable = Boolean(restored);
  const save = () => {
    try {
      storage?.setItem(TAB_KEY, JSON.stringify({ scope, session,
        login: login && { id: login.id, attempt: login.attempt, scope: login.scope }, returned }));
    } catch {}
  };
  const send = (type, body) => child?.postMessage(packet(session, type, body), page.origin);
  const publish = () => { if (child && !child.closed) send("state", { state: getState() }); };
  const fail = (error) => { send("error", { message: error.message }); onError?.(error, "request"); };
  const receive = async (event) => {
    if (adoptable && !child && session && event.origin === page.origin && event.source && matches(event.data, session)) {
      child = event.source; adoptable = false;
    }
    if (!child || event.origin !== page.origin || event.source !== child || !matches(event.data, session)) return;
    const data = event.data;
    const activeSession = session;
    if (data.type === "ready") return publish();
    if (data.type === "destination" && onDestination) {
      // "direct" asks for an address no claim of the wallet's own is paid to.
      if (data.provider !== null && data.provider !== "direct" && !isFaucetProvider(data.provider)) return;
      let result;
      try { result = { address: await onDestination(data.provider) }; }
      catch (error) { result = { error: error.message }; }
      if (session === activeSession && child === event.source && !child.closed) {
        send("destination", { id: data.id, ...result });
      }
      return;
    }
    if (data.type === "ask") {
      // A refused ask is still answered: the page is already busy with it,
      // and holds a blank tab for a sign-in, until it hears `done`.
      if (!["welcome", "claim", "signin"].includes(data.action)
        || (data.action === "signin" && !isFaucetProvider(data.provider))) return send("done", { id: data.id });
      if (asking || returning) {
        send("error", { message: "The wallet is finishing another faucet request. Try again in a moment." });
        return send("done", { id: data.id });
      }
      asking = true;
      try {
        // A claim may name the sign-in whose coins it is for.
        await onAsk({ provider: data.action !== "welcome" && isFaucetProvider(data.provider) ? data.provider : null, claim: data.action === "claim",
          expectedAddress: typeof data.address === "string" && /^[0-9a-f]{64}$/.test(data.address) ? data.address : null,
          navigate: (href, binding) => {
            if (session !== activeSession || !child || child.closed) throw new Error("Open Faucet again to continue sign-in.");
            const target = new URL(href);
            if (target.origin !== api.origin || !target.pathname.startsWith(`${api.pathname.replace(/\/$/, "")}/login/`)) {
              throw new Error("The sign-in address does not belong to this faucet.");
            }
            login = { ...binding, id: data.id };
            save();
            send("login", { href: target.href, id: data.id });
          },
        });
      } catch (error) { fail(error); }
      finally { asking = false; publish(); send("done", { id: data.id }); }
    }
    if (data.type === "return") {
      // A retransmission of the sign-in already saved is acknowledged again,
      // also after a reload of this tab (the acknowledgement may have been
      // lost), and never saved a second time.
      if (returned !== null && returned === data.id) return send("returned", { id: data.id });
      if (login?.id !== data.id || returning || typeof data.search !== "string" || data.search.length > 2048) return;
      returning = true;
      try {
        await onReturn({ ...login, search: data.search });
        returned = data.id;
        if (login?.id === data.id) login = null;
        save();
        send("returned", { id: data.id });
      } catch (error) { fail(error); }
      finally { returning = false; publish(); }
    }
  };
  host.addEventListener("message", receive);
  return {
    open() {
      if (child && !child.closed) { child.focus(); publish(); return true; }
      session = host.crypto.randomUUID();
      login = null; returned = null; adoptable = false;
      save();
      page.hash = new URLSearchParams({ session, wallet: host.location.origin }).toString();
      child = host.open(page.href, "_blank");
      if (!child) onError?.(new Error("Allow a new tab to open Faucet, then try again."), "open");
      return !!child;
    },
    publish,
    // Retiring this wallet scope also forgets its record, so another
    // wallet's controller cannot reattach to this wallet's faucet tab. A
    // record another scope wrote (the one a reload is restoring) is kept.
    dispose() {
      send("disconnected");
      host.removeEventListener("message", receive);
      try { if (storage && JSON.parse(storage.getItem(TAB_KEY))?.scope === scope) storage.removeItem(TAB_KEY); } catch {}
      child = null; login = null; adoptable = false;
    },
  };
}

// The faucet page has no wallet of its own. An OAuth tab returns through a
// same-origin BroadcastChannel so provider opener isolation cannot break the
// wallet connection. Its result is retained until the wallet saves it.
// `onNames` hears a names sign-in a sign-in tab's return carried (the
// fragment, `relayFaucetCallback`), for the page's opt-in. `signInPass`, given
// a login address the page accepted, resolves to the address to open, with
// the faucet's sign-in pass added where it asks for one (sign-in-pass.js),
// while the tab says the browser is being checked; it throws to stop the
// sign-in, its message shown.
export function connectFaucetPage({ host = window, faucet = "/faucet", walletOrigin = host.location.origin, onState, onError, onDisconnected, onBusy = () => {}, onNames = () => {}, signInPass = null }) {
  const params = new URLSearchParams(host.location.hash.slice(1));
  const session = params.get("session");
  const wallet = params.get("wallet");
  if (!session || !wallet || !host.opener) { onDisconnected(); return null; }
  let origin;
  try {
    const allowed = new URL(walletOrigin);
    origin = new URL(wallet).origin;
    // The URL fragment is routing metadata, never authority to start OAuth.
    // Only the wallet origin configured in this deployment may supply requests.
    if (!["https:", "http:"].includes(allowed.protocol) || origin !== allowed.origin) {
      onDisconnected(); return null;
    }
  } catch { onDisconnected(); return null; }
  const api = new URL(faucet, host.location.href);
  let auth = null, channel = null, lastReturn = null, destination = null, received = false, lastSeen = Date.now();
  const send = (type, body) => host.opener.postMessage(packet(session, type, body), origin);
  const clearAuth = () => {
    auth = null;
    try { host.sessionStorage.removeItem(LOGIN_KEY); } catch {}
  };
  const listenForReturn = () => {
    channel?.close();
    channel = new host.BroadcastChannel(callbackChannel(session));
    channel.onmessage = ({ data }) => {
      if (data?.type !== "result" || data.id !== auth?.id || typeof data.search !== "string") return;
      if (typeof data.names === "string") onNames(data.names);
      lastReturn = { id: data.id, search: data.search };
      send("return", lastReturn);
    };
  };
  // Reloading the faucet page can reconnect to an OAuth tab still open.
  try {
    const saved = JSON.parse(host.sessionStorage.getItem(LOGIN_KEY));
    if (saved?.session === session && saved.id && host.BroadcastChannel) {
      auth = { id: saved.id, tab: null, started: true };
      listenForReturn();
    }
  } catch {}
  const receive = (event) => {
    if (event.source !== host.opener || event.origin !== origin || !matches(event.data, session)) return;
    const data = event.data;
    lastSeen = Date.now();
    if (data.type === "state") { received = true; onState(data.state); }
    if (data.type === "destination" && destination?.id === data.id) {
      const { resolve } = destination;
      destination = null;
      resolve(data);
    }
    if (data.type === "disconnected") { received = false; onDisconnected(); }
    // A sign-in tab still open keeps the page busy: it still holds the ask.
    if (data.type === "error") { onError(data.message); onBusy(Boolean(auth?.tab && !auth.tab.closed)); }
    if (data.type === "done") {
      if (auth && !auth.started) { auth.tab?.close(); clearAuth(); }
      onBusy(Boolean(auth?.tab));
    }
    if (data.type === "login" && auth?.id === data.id) {
      const href = new URL(data.href);
      // Deployment keeps login on this page's origin, including its cookie,
      // and the address names a supported sign-in as its last segment.
      const provider = /\/login\/([^/]+)$/.exec(href.pathname)?.[1];
      if (href.origin !== api.origin || !isFaucetProvider(provider)) {
        auth.tab?.close(); clearAuth(); onError("This sign-in is not hosted at the faucet page."); return;
      }
      // Started before any pass is asked for: the wallet's `done` follows at
      // once, and must not close the tab meanwhile.
      auth.started = true;
      if (!signInPass) { auth.tab?.location.replace(href.href); return; }
      const asked = auth;
      try { if (asked.tab) asked.tab.document.body.textContent = "Checking this browser…"; } catch {}
      signInPass(href.href).then((target) => {
        if (auth === asked) asked.tab?.location.replace(target);
      }, (error) => {
        if (auth !== asked) return;
        asked.tab?.close(); clearAuth(); onBusy(false);
        onError(error?.message || "Could not start sign-in. Try again.");
      });
    }
    if (data.type === "returned" && auth?.id === data.id) {
      channel?.postMessage({ type: "saved", id: data.id });
      lastReturn = null; clearAuth(); onBusy(false);
    }
  };
  host.addEventListener("message", receive);
  send("ready");
  const timer = host.setInterval(() => {
    if (!host.opener || host.opener.closed || Date.now() - lastSeen > 15000) { received = false; onDisconnected(); }
    if (!host.opener || host.opener.closed) return;
    // A popup can finish before its first listener mounts; retry its public
    // result until acknowledged. This also retries a failed durable save.
    if (lastReturn) send("return", lastReturn);
    // A tab that reads closed after its login began may only be isolated
    // from this page by the provider's opener policy, so its result is still
    // awaited: the page stops waiting on the tab, and another sign-in may
    // replace it. One closed before its login began has nothing to return.
    if (auth?.tab?.closed && !lastReturn) {
      if (auth.started) auth.tab = null; else clearAuth();
      onBusy(false);
    }
    send("ready");
  }, 1000);
  return {
    destination(provider, resolve) {
      if (!received) return;
      const id = host.crypto.randomUUID();
      destination = { id, resolve };
      send("destination", { provider, id });
    },
    ask(action, provider, address) {
      if (!received) return;
      if (auth?.tab && !auth.tab.closed) { onError("Finish or close the sign-in tab first."); return; }
      const id = host.crypto.randomUUID();
      if (action === "signin") {
        if (!host.BroadcastChannel) { onError("Use an up-to-date browser for sign-in."); return; }
        const tab = host.open("about:blank", "_blank");
        if (!tab) { onError("Allow the sign-in tab, then try again."); return; }
        // The tab has to open inside the tap, before the wallet has the
        // login address, so it says what it is waiting for instead of
        // showing a blank page.
        try {
          const name = isFaucetProvider(provider) ? `${FAUCET_PROVIDERS[provider]} sign-in` : "sign-in";
          tab.document.title = "Faucet sign-in";
          tab.document.documentElement.style.colorScheme = "light dark";
          tab.document.body.style.cssText = "font: 15px system-ui, sans-serif; text-align: center; margin: 30vh 16px 0";
          tab.document.body.textContent = `Opening ${name}…`;
        } catch {}
        try {
          tab.sessionStorage.setItem(CALLBACK_KEY, JSON.stringify({ session, id, provider }));
          host.sessionStorage.setItem(LOGIN_KEY, JSON.stringify({ session, id }));
          tab.opener = null;
          auth = { id, tab, started: false };
          lastReturn = null;
          listenForReturn();
        } catch {
          tab.close(); clearAuth(); onError("Allow browser storage before starting sign-in."); return;
        }
      }
      onBusy(true);
      send("ask", { action, provider, id, ...(address ? { address } : {}) });
    },
    dispose() { host.clearInterval(timer); host.removeEventListener("message", receive); channel?.close(); },
  };
}

// The sign-in tab's return goes to the faucet page, the result in `search`
// for the wallet. A names sign-in the faucet issued with it (`#names=…`,
// the faucet's opt-in) goes to the page alone as `names`, the fragment,
// for it to offer: never on to the wallet tab, which links an account only
// from its own app's address, once its user says so.
export function relayFaucetCallback({ host = window, onSaved }) {
  let marker;
  try { marker = JSON.parse(host.sessionStorage.getItem(CALLBACK_KEY)); } catch {}
  if (!marker?.session || !marker?.id || !new URLSearchParams(host.location.search).has("faucet") || !host.BroadcastChannel) return null;
  const channel = new host.BroadcastChannel(callbackChannel(marker.session));
  const names = /^#names=signed_in&/.test(host.location.hash) && host.location.hash.length <= 512 ? host.location.hash : null;
  const send = () => channel.postMessage({ type: "result", id: marker.id, search: host.location.search, ...(names ? { names } : {}) });
  const timer = host.setInterval(send, 1000);
  channel.onmessage = ({ data }) => {
    if (data?.type !== "saved" || data.id !== marker.id) return;
    host.clearInterval(timer); channel.close();
    try { host.sessionStorage.removeItem(CALLBACK_KEY); } catch {}
    const url = new URL(host.location.href);
    for (const name of ["faucet", "provider", "before"]) url.searchParams.delete(name);
    url.hash = "";
    host.history.replaceState(null, "", url.href);
    onSaved({ provider: marker.provider });
  };
  send();
  return () => { host.clearInterval(timer); channel.close(); };
}
