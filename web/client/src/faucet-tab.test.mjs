import assert from "node:assert/strict";
import test from "node:test";
import { CALLBACK_KEY, TAB_KEY, callbackChannel, connectFaucetPage, createFaucetTab, faucetPageState, pendingFaucetLogin, relayFaucetCallback } from "./faucet-tab.js";

const protocol = "glass-faucet-page-v1";
const tick = async () => { await new Promise(resolve => setImmediate(resolve)); };
let sequence = 0;
const storage = () => {
  const saved = new Map();
  return { getItem: key => saved.get(key) ?? null, setItem: (key, value) => saved.set(key, value), removeItem: key => saved.delete(key) };
};
function browser(href) {
  const listeners = new Map(), timers = new Set();
  const host = {
    location: new URL(href), crypto: { randomUUID: () => `session-${++sequence}` },
    sessionStorage: storage(), closed: false, focused: 0, timers,
    addEventListener(type, handler) { if (!listeners.has(type)) listeners.set(type, new Set()); listeners.get(type).add(handler); },
    removeEventListener(type, handler) { listeners.get(type)?.delete(handler); },
    async emit(data, origin, source) { await Promise.all([...(listeners.get("message") ?? [])].map(fn => fn({ data, origin, source }))); },
    setInterval(fn) { timers.add(fn); return fn; }, clearInterval(fn) { timers.delete(fn); },
    close() { host.closed = true; }, focus() { host.focused++; },
    history: { replaceState(_state, _title, url) { host.location.href = new URL(url, host.location.href).href; } },
  };
  host.location.replace = url => { host.location.href = url; };
  return host;
}
function broadcast() {
  const channels = new Set();
  return class Channel {
    constructor(name) { this.name = name; channels.add(this); }
    postMessage(data) { for (const channel of channels) if (channel !== this && channel.name === this.name) queueMicrotask(() => channel.onmessage?.({ data })); }
    close() { channels.delete(this); }
  };
}
const state = () => ({ offers: { providers: ["github"], welcome: true, amounts: { welcome: 5 } }, asks: [], coordinationAvailable: true });
function walletPage(options = {}) {
  const wallet = browser("https://wallet.test/"), page = browser("https://faucet.test/");
  const asks = [], returns = [], errors = [], messages = [];
  wallet.open = href => { page.location.href = href; return page; };
  page.postMessage = (data, origin) => { messages.push({ data, origin }); return page.emit(data, wallet.location.origin, wallet); };
  wallet.postMessage = (data, origin) => wallet.emit(data, page.location.origin, page);
  page.opener = wallet;
  const controller = createFaucetTab({ url: page.location.href, faucet: "https://faucet.test/faucet", host: wallet,
    getState: state, onAsk: async value => { asks.push(value); }, onReturn: async value => { returns.push(value); }, onError: error => errors.push(error), ...options });
  controller.open();
  const session = new URLSearchParams(page.location.hash.slice(1)).get("session");
  const emit = (type, body = {}, origin = page.location.origin, source = page) => wallet.emit({ protocol, session, type, ...body }, origin, source);
  return { wallet, page, asks, returns, errors, messages, controller, session, emit };
}

test("only the opened faucet tab can ask; opening, discovery and forged messages do not submit", async () => {
  const app = walletPage();
  try {
    await app.emit("ready");
    assert.equal(app.asks.length, 0);
    assert.equal(app.messages.at(-1).data.type, "state");
    assert.equal(app.messages.at(-1).origin, "https://faucet.test");
    assert.equal(new URL(app.page.location.href).search, "");
    await app.emit("ask", { action: "welcome" }, "https://attacker.test");
    await app.emit("ask", { action: "welcome" }, "https://faucet.test", {});
    await app.emit("ask", { action: "signin", provider: "attacker" });
    await app.emit("ask", { action: "pay" });
    assert.equal(app.asks.length, 0);
    await app.emit("ask", { action: "welcome" });
    assert.equal(app.asks.length, 1);
    assert.equal(app.asks[0].claim, false);
    // A claim may name the sign-in it is for; a welcome never does.
    await app.emit("ask", { action: "claim", provider: "x" });
    await app.emit("ask", { action: "claim", provider: "attacker" });
    await app.emit("ask", { action: "welcome", provider: "x" });
    assert.deepEqual(app.asks.slice(1).map(({ provider, claim }) => [provider, claim]), [["x", true], [null, true], [null, false]]);
    app.asks.length = 1;
    app.controller.open(); assert.equal(app.page.focused, 1);
    app.controller.dispose();
    await app.emit("ask", { action: "welcome" });
    assert.equal(app.asks.length, 1, "a retired wallet scope no longer accepts requests");
  } finally { app.controller.dispose(); }
});

test("presentation snapshots exclude wallet identities, requests, tokens and payment baselines", () => {
  const snapshot = faucetPageState({ ...state(), secret: "seed", claims: { claimable: true, token: "bearer" },
    asks: [{ provider: "github", state: "queued", request: "receiving-request", address: "address", before: ["coin"], attempt: "attempt", scope: "identity", token: "bearer" },
      { provider: "x", state: "failed", note: "Sign-in cancelled", refused: true, request: "receiving-request", attempt: "attempt", scope: "identity" }] });
  assert.doesNotMatch(JSON.stringify(snapshot), /seed|bearer|receiving-request|identity|coin|attempt|address/);
  assert.equal(snapshot.asks[0].state, "queued");
  // Whether a failure was a sign-in's refusal decides if the pane shows it.
  assert.equal(snapshot.asks[0].refused, undefined);
  assert.equal(snapshot.asks[1].refused, true);
  assert.equal(snapshot.claims.claimable, true);
  // Of the faucet's status, its day and campaign alone.
  const status = { today: 20, campaign: { start: 19, days: 28, repeat: true }, issuer: "https://faucet.test", token_keys: [{ day: 0, key: "k" }] };
  const withStatus = faucetPageState({ ...state(), offers: { ...state().offers, status } });
  assert.deepEqual(withStatus.offers.status, { today: 20, campaign: { start: 19, days: 28, repeat: true } });
  assert.equal(faucetPageState(state()).offers.status ?? null, null);
});

test("OAuth navigation and callback acknowledgements remain bound to the saved attempt", async () => {
  let admitted = false, saveFails = true;
  const app = walletPage({ onAsk: async ({ navigate }) => {
    admitted = true;
    await navigate("https://faucet.test/faucet/login/github?tokens=blinded", { scope: "wallet-binding", attempt: "attempt-a" });
  }, onReturn: async result => { app.returns.push(result); if (saveFails) throw new Error("Storage full"); } });
  try {
    await app.emit("ask", { action: "signin", provider: "github", id: "login-a" });
    assert.equal(admitted, true);
    assert.equal(app.messages.find(({ data }) => data.type === "login").data.href, "https://faucet.test/faucet/login/github?tokens=blinded");
    await app.emit("return", { id: "other-login", search: "?faucet=issued&provider=github" });
    assert.equal(app.returns.length, 0);
    await app.emit("return", { id: "login-a", search: "?faucet=issued&provider=github" });
    assert.equal(app.messages.some(({ data }) => data.type === "returned"), false, "no acknowledgement before the save");
    saveFails = false;
    await app.emit("return", { id: "login-a", search: "?faucet=issued&provider=github" });
    assert.equal(app.messages.at(-2).data.type, "returned");
    assert.equal(app.returns.at(-1).attempt, "attempt-a");
    assert.equal(app.returns.at(-1).scope, "wallet-binding");
    await app.emit("return", { id: "login-a", search: "?faucet=issued&provider=github" });
    assert.equal(app.returns.length, 2, "retransmission acknowledges without redeeming twice");
  } finally { app.controller.dispose(); }
});

test("a blocked faucet tab reports an actionable error before any submission", () => {
  const host = browser("https://wallet.test/"); host.open = () => null;
  const errors = [];
  const controller = createFaucetTab({ host, url: "https://faucet.test/", faucet: "https://faucet.test/faucet", getState: state,
    onAsk: () => assert.fail("must not submit"), onError: (error, kind) => errors.push({ error, kind }) });
  try {
    controller.open();
    assert.match(errors[0].error.message, /Allow a new tab/);
    assert.equal(errors[0].kind, "open", "only a tab that did not open is reported as such");
  } finally { controller.dispose(); }
});

test("a failed ask or returned sign-in is reported as a failed request, not as a tab that did not open", async () => {
  const kinds = [];
  const app = walletPage({ onAsk: async () => { throw new Error("Faucet is busy"); }, onError: (error, kind) => kinds.push([error.message, kind]) });
  try {
    await app.emit("ask", { action: "welcome", id: "welcome" });
    assert.deepEqual(kinds, [["Faucet is busy", "request"]]);
    assert.equal(app.messages.find(({ data }) => data.type === "error").data.message, "Faucet is busy");
  } finally { app.controller.dispose(); }
});

test("a welcome-only main wallet uses the separate page without OAuth or BroadcastChannel", async () => {
  const app = walletPage({ getState: () => ({ ...state(), offers: { ...state().offers, providers: [] } }) });
  let shown;
  const connection = connectFaucetPage({ host: app.page, walletOrigin: app.wallet.location.origin, onState: value => { shown = value; },
    onError: error => assert.fail(error), onDisconnected: () => assert.fail("wallet is connected") });
  try {
    assert.deepEqual(shown.offers.providers, []);
    assert.equal(app.page.BroadcastChannel, undefined);
    assert.equal(app.asks.length, 0);
    connection.ask("welcome");
    await tick();
    assert.equal(app.asks.length, 1);
    assert.equal(app.asks[0].provider, null);
    assert.equal(app.asks[0].claim, false);
    assert.equal(app.wallet.location.href, "https://wallet.test/");
  } finally { connection.dispose(); app.controller.dispose(); }
});

test("sign-in survives provider opener isolation and a faucet-page reload, clearing its callback only after save", async () => {
  let release;
  const saved = new Promise(resolve => { release = resolve; });
  const app = walletPage({ onAsk: async ({ navigate }) => navigate("https://faucet.test/faucet/login/github?tokens=blind", { attempt: "attempt", scope: "scope" }),
    onReturn: async result => { app.returns.push(result); await saved; } });
  app.page.BroadcastChannel = broadcast();
  const auth = browser("about:blank"); auth.BroadcastChannel = app.page.BroadcastChannel;
  auth.document = { documentElement: { style: {} }, body: { style: {} } };
  let openedInTap = false;
  app.page.open = () => { openedInTap = true; return auth; };
  const errors = [], states = [];
  const connect = () => connectFaucetPage({ host: app.page, walletOrigin: app.wallet.location.origin, onState: value => states.push(value), onError: value => errors.push(value), onDisconnected: () => {} });
  let connection = connect(), callback;
  try {
    connection.ask("signin", "github");
    assert.equal(openedInTap, true, "the auth tab is reserved before asynchronous wallet work");
    assert.equal(auth.opener, null, "a provider has no wallet or faucet opener to navigate");
    assert.equal(auth.document.body.textContent, "Opening GitHub sign-in…", "the reserved tab is not left blank");
    assert.equal(JSON.parse(auth.sessionStorage.getItem(CALLBACK_KEY)).provider, "github");
    await tick();
    assert.equal(auth.location.href, "https://faucet.test/faucet/login/github?tokens=blind");
    connection.dispose(); connection = connect();
    auth.location.href = "https://faucet.test/?faucet=issued&provider=github&keep=1";
    let acknowledged = false;
    callback = relayFaucetCallback({ host: auth, onSaved: ({ provider }) => { acknowledged = provider === "github"; } });
    await tick();
    assert.equal(app.returns.length, 1);
    assert.equal(acknowledged, false);
    assert.equal(auth.location.search.includes("faucet=issued"), true);
    for (const timer of auth.timers) timer();
    await tick(); assert.equal(app.returns.length, 1, "an in-flight return is not redeemed twice");
    release(); await tick();
    assert.equal(acknowledged, true);
    assert.equal(auth.location.search, "?keep=1");
    assert.equal(auth.sessionStorage.getItem(CALLBACK_KEY), null);
    assert.deepEqual(errors, []);
    assert.ok(states.length);
  } finally { release(); callback?.(); connection?.dispose(); app.controller.dispose(); }
});

// The faucet's opt-in: a names sign-in an X sign-in's return carried goes
// to the faucet page alone, for its offer; the wallet gets the faucet's
// result and never the code; and the sign-in tab drops it from its address.
test("a names sign-in a return carries reaches the faucet page, not the wallet", async () => {
  const app = walletPage({ onAsk: async ({ navigate }) => navigate("https://faucet.test/faucet/login/x?tokens=blind&names=1", { attempt: "attempt", scope: "scope" }) });
  app.page.BroadcastChannel = broadcast();
  const auth = browser("about:blank"); auth.BroadcastChannel = app.page.BroadcastChannel;
  auth.document = { documentElement: { style: {} }, body: { style: {} } };
  app.page.open = () => auth;
  const offered = [];
  const connection = connectFaucetPage({ host: app.page, walletOrigin: app.wallet.location.origin, onState: () => {}, onError: () => {}, onDisconnected: () => {}, onNames: hash => offered.push(hash) });
  let callback;
  try {
    connection.ask("signin", "x");
    await tick();
    const names = "#names=signed_in&code=AbC-d_e012345678901&handle=max&id=42";
    auth.location.href = `https://faucet.test/?faucet=issued&provider=x${names}`;
    callback = relayFaucetCallback({ host: auth, onSaved: () => {} });
    await tick(); await tick();
    assert.deepEqual(offered, [names]);
    assert.equal(app.returns.length, 1);
    assert.doesNotMatch(JSON.stringify(app.returns), /AbC-d_e012345678901/, "the wallet tab never gets the code");
    assert.equal(auth.location.hash, "", "taken out of the sign-in tab's address");
  } finally { callback?.(); connection.dispose(); app.controller.dispose(); }
  // The page state says only whether the wallet has room for another handle.
  assert.equal(faucetPageState({ ...state(), tipsFull: true }).tipsFull, true);
  assert.equal(faucetPageState({ ...state(), tipsFull: ["1", "2"] }).tipsFull, false);
  assert.equal(faucetPageState(state()).tipsFull, false);
});

test("a sign-in tab that reads closed after its login began still returns its result", async () => {
  const app = walletPage({ onAsk: async ({ navigate }) => navigate("https://faucet.test/faucet/login/x?tokens=blind", { attempt: "attempt", scope: "scope" }) });
  app.page.BroadcastChannel = broadcast();
  const auth = browser("about:blank"); auth.BroadcastChannel = app.page.BroadcastChannel;
  app.page.open = () => auth;
  const busy = [];
  const connection = connectFaucetPage({ host: app.page, walletOrigin: app.wallet.location.origin, onState() {}, onError: error => assert.fail(error), onDisconnected() {}, onBusy: value => busy.push(value) });
  let callback;
  try {
    connection.ask("signin", "x");
    await tick();
    assert.equal(busy.at(-1), true);
    // The provider's opener policy: this page's handle reads closed while the tab lives on.
    auth.closed = true;
    for (const timer of app.page.timers) timer();
    assert.equal(busy.at(-1), false, "the page stops waiting on a tab it cannot see");
    auth.location.href = "https://faucet.test/?faucet=issued&provider=x";
    let acknowledged = false;
    callback = relayFaucetCallback({ host: auth, onSaved: () => { acknowledged = true; } });
    await tick();
    assert.equal(app.returns.length, 1);
    assert.equal(app.returns[0].attempt, "attempt");
    assert.equal(acknowledged, true);
  } finally { callback?.(); connection.dispose(); app.controller.dispose(); }
});

test("the faucet page opens only a login address for a supported sign-in", async () => {
  for (const [path, accepted] of [["login/github", true], ["login/x", true], ["login/attacker", false], ["login/github/more", false], ["login/githubx", false]]) {
    const href = `https://faucet.test/faucet/${path}?tokens=blind`;
    const app = walletPage({ onAsk: async ({ navigate }) => navigate(href, { attempt: "attempt", scope: "scope" }) });
    app.page.BroadcastChannel = broadcast();
    const auth = browser("about:blank");
    app.page.open = () => auth;
    const errors = [];
    const connection = connectFaucetPage({ host: app.page, walletOrigin: app.wallet.location.origin, onState() {}, onError: error => errors.push(error), onDisconnected() {} });
    try {
      connection.ask("signin", "github");
      await tick();
      if (accepted) {
        assert.equal(auth.location.href, href, path);
        assert.deepEqual(errors, [], path);
      } else {
        assert.equal(auth.location.href, "about:blank", `${path} is not opened`);
        assert.equal(auth.closed, true, `${path} closes the reserved tab`);
        assert.deepEqual(errors, ["This sign-in is not hosted at the faucet page."], path);
      }
    } finally { connection.dispose(); app.controller.dispose(); }
  }
});

test("with a sign-in pass the tab waits on the browser check, then opens the login with the pass", async () => {
  let release;
  const href = "https://faucet.test/faucet/login/github?tokens=blind";
  const app = walletPage({ onAsk: async ({ navigate }) => navigate(href, { attempt: "attempt", scope: "scope" }) });
  app.page.BroadcastChannel = broadcast();
  const auth = browser("about:blank");
  auth.document = { documentElement: { style: {} }, body: { style: {} } };
  app.page.open = () => auth;
  const errors = [], busy = [], asked = [];
  const signInPass = async target => { asked.push(target); await new Promise(resolve => { release = resolve; }); return `${target}&pass=one-time`; };
  const connection = connectFaucetPage({ host: app.page, walletOrigin: app.wallet.location.origin, onState() {}, onError: error => errors.push(error), onDisconnected() {}, onBusy: value => busy.push(value), signInPass });
  try {
    connection.ask("signin", "github");
    await tick();
    // The wallet's `done` has come: the tab is kept, checking.
    assert.deepEqual(asked, [href]);
    assert.equal(auth.closed, false);
    assert.equal(auth.document.body.textContent, "Checking this browser…");
    assert.equal(auth.location.href, "about:blank");
    assert.equal(busy.at(-1), true);
    release(); await tick();
    assert.equal(auth.location.href, `${href}&pass=one-time`);
    assert.deepEqual(errors, []);
  } finally { release?.(); connection.dispose(); app.controller.dispose(); }
});

test("a browser check that fails closes the sign-in tab and says why", async () => {
  const app = walletPage({ onAsk: async ({ navigate }) => navigate("https://faucet.test/faucet/login/x?tokens=blind", { attempt: "attempt", scope: "scope" }) });
  app.page.BroadcastChannel = broadcast();
  const auth = browser("about:blank");
  app.page.open = () => auth;
  const errors = [], busy = [];
  const connection = connectFaucetPage({ host: app.page, walletOrigin: app.wallet.location.origin, onState() {}, onError: error => errors.push(error), onDisconnected() {}, onBusy: value => busy.push(value),
    signInPass: async () => { throw new Error("Could not check this browser for sign-in. Try again in a minute."); } });
  try {
    connection.ask("signin", "x");
    await tick(); await tick();
    assert.equal(auth.closed, true);
    assert.equal(auth.location.href, "about:blank");
    assert.deepEqual(errors, ["Could not check this browser for sign-in. Try again in a minute."]);
    assert.equal(busy.at(-1), false);
    assert.equal(app.page.sessionStorage.getItem("glass_faucet_page_login"), null);
  } finally { connection.dispose(); app.controller.dispose(); }
});

test("a sign-in tab closed before its login began is forgotten", async () => {
  let admit;
  const app = walletPage({ onAsk: () => new Promise(resolve => { admit = resolve; }) });
  app.page.BroadcastChannel = broadcast();
  const auth = browser("about:blank");
  app.page.open = () => auth;
  const busy = [];
  const connection = connectFaucetPage({ host: app.page, walletOrigin: app.wallet.location.origin, onState() {}, onError() {}, onDisconnected() {}, onBusy: value => busy.push(value) });
  try {
    connection.ask("signin", "github");
    await tick();
    auth.closed = true;
    for (const timer of app.page.timers) timer();
    assert.equal(busy.at(-1), false);
    assert.equal(app.page.sessionStorage.getItem("glass_faucet_page_login"), null);
  } finally { admit?.(); await tick(); connection.dispose(); app.controller.dispose(); }
});

test("an ask the wallet refuses is answered, so the page is not left busy", async () => {
  let release;
  const app = walletPage({ onAsk: async value => { app.asks.push(value); await new Promise(resolve => { release = resolve; }); } });
  const types = id => app.messages.filter(({ data }) => data.id === id || data.type === "error").map(({ data }) => data.type);
  try {
    const first = app.emit("ask", { action: "welcome", id: "first" });
    await tick();
    await app.emit("ask", { action: "signin", provider: "github", id: "second" });
    assert.equal(app.asks.length, 1, "one ask at a time");
    assert.deepEqual(types("second"), ["error", "done"]);
    await app.emit("ask", { action: "pay", id: "third" });
    assert.equal(app.messages.at(-1).data.type, "done");
    assert.equal(app.messages.at(-1).data.id, "third");
    release(); await first;
    assert.equal(app.messages.at(-1).data.id, "first");
  } finally { release?.(); app.controller.dispose(); }
});

test("blocked sign-in tabs and visits without a wallet connection cannot submit", () => {
  const app = walletPage();
  const errors = [];
  app.page.BroadcastChannel = broadcast(); app.page.open = () => null;
  const connection = connectFaucetPage({ host: app.page, walletOrigin: app.wallet.location.origin, onState() {}, onError: error => errors.push(error), onDisconnected() {} });
  try {
    connection.ask("signin", "github");
    assert.match(errors[0], /Allow the sign-in tab/);
    assert.equal(app.asks.length, 0);
    let disconnected = false;
    assert.equal(connectFaucetPage({ host: browser("https://faucet.test/"), onDisconnected: () => { disconnected = true; } }), null);
    assert.equal(disconnected, true);
  } finally { connection.dispose(); app.controller.dispose(); }
});

test("an unrelated broadcast cannot consume an OAuth callback", async () => {
  const host = browser("https://faucet.test/?faucet=denied"); host.BroadcastChannel = broadcast();
  host.sessionStorage.setItem(CALLBACK_KEY, JSON.stringify({ session: "one", id: "login" }));
  const other = new host.BroadcastChannel(callbackChannel("one"));
  let saved = false;
  const dispose = relayFaucetCallback({ host, onSaved: () => { saved = true; } });
  try {
    other.postMessage({ type: "saved", id: "another-login" }); await tick();
    assert.equal(saved, false); assert.ok(host.location.search);
  } finally { dispose(); other.close(); }
});


test("faucet pages reject unconfigured openers before accepting state or opening sign-in", async () => {
  for (const walletOrigin of ["https://wallet.test", undefined, "invalid", "data:text/plain,opaque"]) {
    const host = browser("https://faucet.test/#session=chosen&wallet=https%3A%2F%2Funrelated.test");
    host.opener = { postMessage: () => assert.fail("must not start a handshake") };
    host.open = () => assert.fail("must not open sign-in");
    let disconnected = false;
    assert.equal(connectFaucetPage({ host, walletOrigin,
      onState: () => assert.fail("must not accept state"),
      onDisconnected: () => { disconnected = true; },
    }), null);
    assert.equal(disconnected, true);
    await host.emit({ protocol, session: "chosen", type: "state", state: state() }, "https://unrelated.test", host.opener);
  }
});

test("a fragment naming the trusted wallet cannot authorize a different message origin or window", async () => {
  const host = browser("https://faucet.test/#session=chosen&wallet=https%3A%2F%2Fwallet.test");
  host.opener = { postMessage() {} };
  let states = 0;
  const connection = connectFaucetPage({ host, walletOrigin: "https://wallet.test",
    onState: () => { states++; }, onDisconnected: () => assert.fail("configured origin"),
  });
  const data = { protocol, session: "chosen", type: "state", state: state() };
  try {
    await host.emit(data, "https://unrelated.test", host.opener);
    await host.emit(data, "https://wallet.test", {});
    assert.equal(states, 0);
    await host.emit(data, "https://wallet.test", host.opener);
    assert.equal(states, 1);
  } finally { connection.dispose(); }
});

test("local faucet pages default to their own origin", async () => {
  const host = browser("http://127.0.0.1:3000/faucet-page#session=local&wallet=http%3A%2F%2F127.0.0.1%3A3000");
  host.opener = { postMessage() {} };
  let shown;
  const connection = connectFaucetPage({ host, onState: value => { shown = value; },
    onDisconnected: () => assert.fail("same-origin wallet is allowed"),
  });
  try {
    await host.emit({ protocol, session: "local", type: "state", state: state() }, host.location.origin, host.opener);
    assert.deepEqual(shown, state());
  } finally { connection.dispose(); }
});

// A wallet tab reloaded while the user is at the provider: the faucet page and
// its sign-in tab are still open, and the page still posts to its opener.
const signInAsk = async ({ navigate }) => navigate("https://faucet.test/faucet/login/github?tokens=blind", { attempt: "attempt-a", scope: "binding-a" });
function reloadWallet(app, { scope = "wallet-a", storage = app.wallet.sessionStorage } = {}) {
  const host = browser("https://wallet.test/"); host.sessionStorage = storage;
  const returns = [], asks = [];
  const controller = createFaucetTab({ host, url: "https://faucet.test/", faucet: "https://faucet.test/faucet", scope, getState: state,
    onAsk: async value => { asks.push(value); }, onReturn: async value => { returns.push(value); }, onError: error => assert.fail(error) });
  const emit = (type, body = {}, { origin = "https://faucet.test", source = app.page, session = app.session } = {}) =>
    host.emit({ protocol, session, type, ...body }, origin, source);
  return { host, controller, returns, asks, emit };
}

test("a reloaded wallet tab reattaches to its faucet page by session and takes the sign-in's result", async () => {
  const app = walletPage({ scope: "wallet-a", onAsk: signInAsk });
  let reloaded;
  try {
    await app.emit("ask", { action: "signin", provider: "github", id: "login-a" });
    assert.deepEqual(JSON.parse(app.wallet.sessionStorage.getItem(TAB_KEY)),
      { scope: "wallet-a", session: app.session, login: { id: "login-a", attempt: "attempt-a", scope: "binding-a" }, returned: null },
      "only the session and the attempt's public routing ids are kept");
    assert.deepEqual(pendingFaucetLogin(app.wallet.sessionStorage, "wallet-a"), { id: "login-a", attempt: "attempt-a", scope: "binding-a" });
    assert.equal(pendingFaucetLogin(app.wallet.sessionStorage, "wallet-b"), null, "another wallet scope has no pending sign-in here");
    reloaded = reloadWallet(app);
    app.messages.length = 0;
    await reloaded.emit("ready");
    assert.equal(app.messages.at(-1).data.type, "state", "the first packet with the session adopts its window");
    assert.equal(app.messages.at(-1).data.session, app.session);
    const search = "?faucet=issued&provider=github";
    await reloaded.emit("return", { id: "login-a", search });
    assert.deepEqual(reloaded.returns, [{ attempt: "attempt-a", scope: "binding-a", id: "login-a", search }]);
    assert.equal(app.messages.at(-2).data.type, "returned");
    assert.deepEqual(JSON.parse(app.wallet.sessionStorage.getItem(TAB_KEY)),
      { scope: "wallet-a", session: app.session, login: null, returned: "login-a" }, "a saved sign-in is no longer pending");
    assert.equal(pendingFaucetLogin(app.wallet.sessionStorage, "wallet-a"), null);
    await reloaded.emit("return", { id: "login-a", search });
    assert.equal(reloaded.returns.length, 1, "a retransmission is acknowledged, not saved twice");
    assert.equal(app.messages.at(-1).data.type, "returned");
    reloaded.controller.open();
    assert.equal(app.page.focused, 1, "the adopted tab is the wallet's faucet tab");
  } finally { reloaded?.controller.dispose(); app.controller.dispose(); }
});

test("a sign-in whose acknowledgement was lost is acknowledged again after a wallet reload, without a second save", async () => {
  // Each reload leaves its predecessor's controller behind undisposed, as a
  // page unload does; they are disposed only at the end.
  const app = walletPage({ scope: "wallet-a", onAsk: signInAsk });
  const controllers = [app.controller];
  try {
    await app.emit("ask", { action: "signin", provider: "github", id: "login-a" });
    const search = "?faucet=issued&provider=github";
    await app.emit("return", { id: "login-a", search });
    assert.equal(app.returns.length, 1);
    // The `returned` packet never reached the page (it was reloading), and
    // then the wallet tab reloads too.
    const reloaded = reloadWallet(app); controllers.push(reloaded.controller);
    app.messages.length = 0;
    await reloaded.emit("return", { id: "login-a", search });
    assert.deepEqual(app.messages.map(({ data }) => [data.type, data.id]), [["returned", "login-a"]], "the retransmission is acknowledged");
    assert.equal(reloaded.returns.length, 0, "a saved sign-in is not saved again");
    await reloaded.emit("return", { id: "login-b", search });
    assert.equal(app.messages.length, 1, "a return for another sign-in is still ignored");
    // A second reload still knows it.
    const again = reloadWallet(app); controllers.push(again.controller);
    await again.emit("return", { id: "login-a", search });
    assert.equal(app.messages.at(-1).data.type, "returned");
    assert.equal(again.returns.length, 0);
    // Opening Faucet again starts a new session that has saved nothing.
    const fresh = reloadWallet(app); controllers.push(fresh.controller);
    fresh.host.open = () => app.page;
    fresh.controller.open();
    assert.equal(JSON.parse(app.wallet.sessionStorage.getItem(TAB_KEY)).returned, null);
  } finally { for (const controller of controllers.reverse()) controller.dispose(); }
});

test("a reloaded wallet tab ignores a malformed saved acknowledgement", async () => {
  const app = walletPage({ scope: "wallet-a", onAsk: signInAsk });
  let reloaded;
  try {
    for (const returned of [7, "", { id: "login-a" }]) {
      app.wallet.sessionStorage.setItem(TAB_KEY, JSON.stringify({ scope: "wallet-a", session: app.session, login: null, returned }));
      reloaded = reloadWallet(app);
      app.messages.length = 0;
      await reloaded.emit("return", { id: "login-a", search: "?faucet=issued&provider=github" });
      assert.equal(app.messages.length, 0, JSON.stringify(returned));
      assert.equal(reloaded.returns.length, 0);
      reloaded.controller.dispose(); reloaded = null;
    }
  } finally { reloaded?.controller.dispose(); app.controller.dispose(); }
});

test("a reloaded wallet tab adopts no window on a wrong session, origin or action, nor without a saved session", async () => {
  const app = walletPage({ scope: "wallet-a", onAsk: signInAsk });
  let reloaded, fresh;
  try {
    await app.emit("ask", { action: "signin", provider: "github", id: "login-a" });
    reloaded = reloadWallet(app);
    app.messages.length = 0;
    const search = "?faucet=issued&provider=github";
    await reloaded.emit("return", { id: "login-a", search }, { session: "guessed" });
    await reloaded.emit("return", { id: "login-a", search }, { origin: "https://attacker.test" });
    await reloaded.emit("return", { id: "login-a", search }, { source: null });
    assert.equal(reloaded.returns.length, 0);
    assert.equal(app.messages.length, 0, "nothing is sent to a window not adopted");
    await reloaded.emit("ready");
    assert.equal(app.messages.at(-1).data.type, "state");
    // Once adopted, only that window speaks for the session.
    const other = { postMessage: () => assert.fail("not the faucet tab") };
    await reloaded.emit("return", { id: "login-a", search }, { source: other });
    await reloaded.emit("ask", { action: "pay", id: "pay" });
    assert.equal(reloaded.returns.length, 0);
    assert.equal(reloaded.asks.length, 0);
    assert.equal(app.messages.at(-1).data.type, "done");
    // A wallet tab with no saved session adopts nothing.
    fresh = reloadWallet(app, { storage: storage() });
    await fresh.emit("return", { id: "login-a", search });
    assert.equal(fresh.returns.length, 0);
  } finally { fresh?.controller.dispose(); reloaded?.controller.dispose(); app.controller.dispose(); }
});

test("another wallet's controller cannot reattach to this wallet's faucet tab", async () => {
  const app = walletPage({ scope: "wallet-a", onAsk: signInAsk });
  let other, later;
  try {
    await app.emit("ask", { action: "signin", provider: "github", id: "login-a" });
    other = reloadWallet(app, { scope: "wallet-b" });
    app.messages.length = 0;
    await other.emit("ready");
    await other.emit("return", { id: "login-a", search: "?faucet=issued&provider=github" });
    assert.equal(app.messages.length, 0);
    assert.equal(other.returns.length, 0);
    // A controller for another scope leaves this wallet's record alone (a
    // reload replaces the loading wallet's controller with this one's).
    other.controller.dispose();
    assert.equal(JSON.parse(app.wallet.sessionStorage.getItem(TAB_KEY)).scope, "wallet-a");
    // Retiring this wallet's own scope forgets its faucet tab.
    app.controller.dispose();
    assert.equal(app.wallet.sessionStorage.getItem(TAB_KEY), null);
    app.messages.length = 0;
    later = reloadWallet(app);
    await later.emit("ready");
    assert.equal(app.messages.length, 0);
  } finally { later?.controller.dispose(); other?.controller.dispose(); app.controller.dispose(); }
});

test("an error while a sign-in tab is open keeps the page busy, and another ask says why it waits", async () => {
  const app = walletPage({ onAsk: async ({ navigate }) => { app.asks.push("signin"); navigate("https://faucet.test/faucet/login/github?tokens=blind", { attempt: "attempt", scope: "scope" }); } });
  app.page.BroadcastChannel = broadcast();
  const auth = browser("about:blank");
  app.page.open = () => auth;
  const busy = [], errors = [];
  const connection = connectFaucetPage({ host: app.page, walletOrigin: app.wallet.location.origin, onState() {}, onError: value => errors.push(value), onDisconnected() {}, onBusy: value => busy.push(value) });
  try {
    connection.ask("signin", "github");
    await tick();
    assert.equal(busy.at(-1), true);
    await app.page.emit({ protocol, session: app.session, type: "error", message: "The wallet is finishing another faucet request." }, app.wallet.location.origin, app.wallet);
    assert.equal(busy.at(-1), true, "the sign-in tab still holds the ask");
    connection.ask("welcome");
    assert.equal(errors.at(-1), "Finish or close the sign-in tab first.");
    assert.equal(app.asks.length, 1, "nothing more is asked while the sign-in tab is open");
    auth.closed = true;
    await app.page.emit({ protocol, session: app.session, type: "error", message: "Try again." }, app.wallet.location.origin, app.wallet);
    assert.equal(busy.at(-1), false, "with the sign-in tab gone the page is free again");
  } finally { connection.dispose(); app.controller.dispose(); }
});

test("the connected faucet can read its selected address and confirm it when submitting", async () => {
  const lookups = [];
  const address = "4b".repeat(32);
  const app = walletPage({ onDestination: async provider => { lookups.push(provider); return address; } });
  const page = connectFaucetPage({ host: app.page, faucet: "/faucet", walletOrigin: app.wallet.location.origin,
    onState() {}, onError: assert.fail, onDisconnected: assert.fail });
  try {
    await app.emit("destination", { provider: "github" }, "https://unrelated.test");
    await app.emit("destination", { provider: "unknown" });
    assert.deepEqual(lookups, []);

    const filled = await new Promise(resolve => page.destination("x", resolve));
    assert.equal(filled.address, address);
    assert.deepEqual(lookups, ["x"]);
    assert.equal((await new Promise(resolve => page.destination("direct", resolve))).address, address);
    assert.deepEqual(lookups, ["x", "direct"]);
    lookups.pop();
    assert.equal(app.asks.length, 0);
    assert.doesNotMatch(app.page.location.href, new RegExp(address));

    page.ask("claim", "x", address);
    await tick();
    assert.equal(app.asks[0].expectedAddress, address);
    assert.equal(app.asks[0].provider, "x");
  } finally {
    page.dispose();
    app.controller.dispose();
  }
});
