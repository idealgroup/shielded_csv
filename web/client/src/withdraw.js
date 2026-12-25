import { isRestarting, restartingError } from "./maintenance.js";
import { newIntentId } from "./payment-intent.js";

// Withdrawing to Bitcoin from Send (web/README.md, Withdraw): what is kept
// in this browser for it, and the words shown. The wallet (client-wallet.js)
// does the withdrawing; main.jsx draws it.
//
// A bridge with a post gate admits each new withdrawal with one token, and a
// public post on X earns a batch of them, or a sign-in does
// (withdraw-sign-in.js). The tokens derive from the seed
// and the bridge answers the same post with the same tokens every time, so
// all this browser has to keep is the post's address and how many of its
// tokens it has used.

// Whether Withdraw is offered. The network names one place to withdraw
// (`withdraw` in network.json, the bridge's address at `url`), and the
// bridge's status names the two ways: its own key, for Bitcoin, and the
// Lightning payout service. Withdraw always offers both, so:
//
// - no `url`: nothing is offered;
// - the bridge answered with a status the wallet refuses, one without its
//   key or without a usable Lightning payout service URL: nothing is
//   offered. `usable(body)` decides, given the status as the bridge sent
//   it: the wallet's own reading of a status (`usable_bridge_status` in
//   the wasm), so Withdraw is offered for no status a withdrawal would
//   refuse. Without `usable` nothing counts as usable;
// - the bridge answered with more than the wallet reads of a status
//   ([`MAX_BRIDGE_STATUS_BYTES`]): nothing is offered either, since every
//   withdrawal would refuse it. The body is read only that far, never
//   whole;
// - the bridge has not answered, could not be reached, or sent no JSON, or
//   its body could not be read within that bound (a response with no
//   stream), or `usable` could not be had (the wasm did not load):
//   Withdraw stays, and
//   each way says so itself when it is used (the wallet asks the bridge
//   again for every withdrawal and refuses an answer without both).
//
// `available` says whether a new withdrawal may start. `configured` says
// only that the network names a bridge: withdrawals already made are
// followed and claimed (Activity's check) whenever it does, whatever the
// status said, since a spent coin is recovered through the claim endpoints
// of the bridge it was made for, at the address and under the key kept with
// it, which need neither the Lightning payout service nor the policy (the
// wallet reads only the gate there, from a status that names the key kept
// with the withdrawal).
//
// `check()` asks the bridge once, within `timeout` milliseconds, and never
// throws; `subscribe(fn)` hears a change of `available`. `recheck()` asks
// again only while Withdraw is not offered, and at most once in
// [`WITHDRAW_RECHECK_MS`]: an answer the wallet refused may have come from
// a bridge since put right (one being replaced as the page loaded, say),
// and without it Withdraw would stay away until the page was loaded again.
// The page calls it when it is shown again and with Activity's checks. `lightning(signal)`
// asks the bridge afresh, within `timeout` or until `signal` aborts, for the
// Lightning payout service's URL its status names, and throws, with a reason
// to show, unless the status is one `usable` accepts: what a routing fee
// quote is asked of (lightning.js), the service a payment then reads from
// the bridge's status too.
export const WITHDRAW_CHECK_MS = 10_000;
export const WITHDRAW_RECHECK_MS = 60_000;

// Most of a bridge's `/status` the wallet reads: `MAX_RESPONSE_BYTES` in
// crates/wallet/src/bridge.rs, which every withdrawal reads the status
// under and `usable_bridge_status` refuses a longer body by. The two are
// kept equal (withdraw-wasm.test.mjs checks the compiled wallet agrees).
export const MAX_BRIDGE_STATUS_BYTES = 64 * 1024;

// `response`'s body as text, or null if it is longer than `limit` bytes,
// counted as the wallet counts them (after any content encoding). Read from
// its stream, which is cancelled once past the limit, so a long body is
// never held whole. A response with no stream is not read at all and this
// throws: reading it would buffer the whole body before it could be
// measured, and a declared length says nothing of an encoded body's size.
// `check()` then counts the bridge as not having answered.
export async function boundedText(response, limit) {
  const reader = response.body?.getReader?.();
  if (!reader) throw new Error("the response's body cannot be read within a bound");
  const chunks = [];
  let length = 0;
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    length += value.byteLength;
    if (length > limit) {
      reader.cancel().catch(() => {});
      return null;
    }
    chunks.push(value);
  }
  const bytes = new Uint8Array(length);
  let at = 0;
  for (const chunk of chunks) {
    bytes.set(chunk, at);
    at += chunk.byteLength;
  }
  return new TextDecoder().decode(bytes);
}
export function createWithdrawRails({ url, fetch = globalThis.fetch, timeout = WITHDRAW_CHECK_MS, usable = () => false, clock = () => performance.now() }) {
  let missing = false;
  let rechecked = -Infinity;
  let rechecking = null;
  const listeners = new Set();
  return {
    get available() { return !!url && !missing; },
    get configured() { return !!url; },
    subscribe(listener) {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    async lightning(signal) {
      if (!url) throw new Error("This network names no bridge to withdraw through");
      const limit = AbortSignal.timeout(timeout);
      const response = await fetch(`${String(url).replace(/\/+$/, "")}/status`, { signal: signal ? AbortSignal.any([signal, limit]) : limit });
      if (isRestarting(response)) throw restartingError();
      if (!response.ok) throw new Error("The bridge did not answer");
      const body = await boundedText(response, MAX_BRIDGE_STATUS_BYTES);
      if (body == null || !(await usable(body))) throw new Error("The bridge names no usable Lightning payout service");
      return JSON.parse(body).lightning;
    },
    recheck() {
      if (!url || !missing) return Promise.resolve();
      if (rechecking) return rechecking;
      const now = clock();
      if (now - rechecked < WITHDRAW_RECHECK_MS) return Promise.resolve();
      rechecked = now;
      rechecking = this.check().finally(() => { rechecking = null; });
      return rechecking;
    },
    async check() {
      if (!url) return;
      let now;
      try {
        const response = await fetch(`${String(url).replace(/\/+$/, "")}/status`, { signal: AbortSignal.timeout(timeout) });
        if (!response.ok) return;
        const body = await boundedText(response, MAX_BRIDGE_STATUS_BYTES);
        if (body == null) {
          now = true;
        } else {
          JSON.parse(body);
          now = !(await usable(body));
        }
      } catch {
        return;
      }
      if (now === missing) return;
      missing = now;
      for (const listener of [...listeners]) listener();
    },
  };
}

// The wallet's side of withdrawals, each operation bound to one wallet.
// `serialized(fn)` runs `fn` in the wallet's turn, under the lock the
// browser's tabs share; `requireWallet()` is the wallet installed now.
//
// A turn can wait behind another tab's restore, and the wallet installed
// when it runs is then not the one the user was looking at when they slid:
// a withdrawal confirmed for one wallet would spend another's coins. So
// `status` answers with the view of the turn that gave it (wallet-view.js),
// and every operation of the wallet's own takes the view it is for and runs
// through `bound`, which refuses (`walletChanged`) before it touches the
// wallet if another is installed, another copy of the same seed included.
// `owner` is the identity the withdrawal tokens are kept under.
// `attempt(view, call)` is the wallet driver's: `call(wallet)` in that
// wallet's turn, its failure carrying what it made (`paymentOutcome`).
// `rails` says whether Withdraw is offered, and whether withdrawals already
// made are followed (`createWithdrawRails`).
export function createWithdrawals({ serialized, bound, attempt, requireWallet, viewOf, rails, chain }) {
  return {
    // Whether a new withdrawal may start.
    get available() { return rails.available; },
    // Whether withdrawals already made are checked and claimed (`list`).
    get configured() { return rails.configured; },
    // What a post calls the chain withdrawals pay on.
    l1: l1Name(chain),
    // Whether `to` is a Bitcoin address of this network's chain: the same
    // for every wallet of the network.
    isAddress: (to) => serialized(() => requireWallet().is_l1_address(String(to))),
    // The script type of the Bitcoin address `to` ("p2wpkh", "p2tr", ...),
    // as the bridge's `fees` are keyed, or undefined for anything that is
    // not a standard address of this network's chain.
    addressType: (to) => serialized(() => requireWallet().l1_address_type(String(to)) ?? undefined),
    // Whether the wallet `view` names has already withdrawn to the Bitcoin
    // address `to`. It refuses a second withdrawal to one unless told to
    // reuse it: payouts are public on Bitcoin, and two to one address are
    // linked there.
    addressUsed: (view, to) => bound(view, (wallet) => wallet.withdrawal_address_used(String(to))),
    // What the bridge pays, the network fee it takes by script type (`fees`,
    // `{}` when it does not say), its post gate and this wallet's post code, with
    // the view the rest is to be asked under (`view`, the one asked of) and
    // its `owner`: asked only of the wallet `view` names, so a screen pinned
    // to one wallet never takes up another's view from a later status read.
    // With `payment`, a withdrawal's id, it is the bridge that withdrawal was
    // made for that is asked (its `bridge` in `list`), and `payment` is kept
    // in the answer: its gate is the one that withdrawal's tokens are of.
    // That answer has the gate and post code only, no policy: it is read
    // whether or not the bridge still names a usable Lightning payout
    // service, and refused if the bridge no longer names the key kept with
    // the withdrawal.
    status: (view, payment) => bound(view, async (wallet) => {
      const answered = viewOf(wallet);
      const status = await wallet.bridge_status(payment == null ? undefined : BigInt(payment));
      return { ...status, ...(payment == null ? {} : { payment: String(payment) }), owner: answered.identity, view: answered };
    }),
    // Claim the post at `post` for the gate's tokens: at the bridge
    // withdrawal `payment` was made for, given one, as `status` was asked.
    // `pass` is the sign-in pass where the gate asks for one
    // (withdraw-sign-in.js), with `post` null where it needs no post.
    tokens: (view, gate, post, payment, pass) => bound(view, (wallet) => wallet.withdrawal_tokens(gate, post ?? undefined, payment == null ? undefined : BigInt(payment), ...(pass ? [pass] : []))),
    // Where the owner of the wallet `view` names signs in with `provider`
    // for the pass `gate` asks for: the address carries the wallet's code.
    signInUrl: (view, gate, provider) => bound(view, (wallet) => wallet.withdrawal_sign_in_url(gate, provider)),
    // Spend a coin to the bridge for `to`. The claim is made at once when
    // the receipt is held; `list` makes it later otherwise. `reuse` is the
    // user's choice, after Send's warning, to withdraw to a Bitcoin address
    // the wallet has withdrawn to before; without it the wallet refuses one.
    // A failure says what this attempt made (`paymentOutcome`: "made",
    // "not-made" or "unknown"), as a payment's does.
    withdraw: (view, to, sats, token, reuse = false) => attempt(view, (wallet) => wallet.withdraw(String(to), BigInt(sats), token ?? undefined, 0, reuse === true)),
    // Every withdrawal after asking its bridge about it and claiming any not
    // with it, with `token` offered to withdrawal `payment` alone, should its
    // bridge refuse its own: `[{ id, bridge, state, needs_token,
    // token_tried, … }]`.
    list: (view, token, payment) => bound(view, (wallet) => wallet.withdrawals(token ?? undefined, token == null || payment == null ? undefined : BigInt(payment))),
    // Where each withdrawal stands as the wallet last recorded it, every
    // one of them and without asking the bridge: `[{ id, state }]`.
    states: (view) => bound(view, (wallet) => wallet.withdrawal_states()),
    // Whether `token` was ever given to one of this wallet's withdrawals,
    // or [`LIGHTNING_ONLY`] when each was a Lightning payment that came back.
    // The wallet is a worker's proxy in the app: each call answers a promise.
    used: (view, token) => bound(view, async (wallet) => {
      if (!(await wallet.withdrawal_token_used(token))) return false;
      return (await wallet.withdrawal_token_for_lightning?.(token)) ? LIGHTNING_ONLY : true;
    }),
  };
}

// What the wallet says of a token whose Lightning payments all came back
// unpaid. The bridge has it spent for their withdrawal id: another Lightning
// payment can take it, under that id (docs/wallet.md, Lightning payments),
// and a Bitcoin withdrawal cannot.
export const LIGHTNING_ONLY = "lightning";

// Where the browser has no locks to tell by: how long a token reserved for
// a withdrawal is left alone by anything but the withdrawal itself.
export const RESERVED_MS = 2 * 60 * 1000;

// The locks the kept tokens are handled under, from the browser's lock
// manager (`navigator.locks`), which every tab of the site shares and which
// lets go of a lock when its page closes.
//
// - `lock(fn)` runs `fn` alone among the tabs. Every write to a gate's
//   record is made under it (saving a post's tokens, taking one, marking it
//   used, giving it back), and so is deciding reservations: a write reads
//   the record and writes it back whole, so one made outside the lock could
//   undo another tab's, handing a token it had just taken out again.
// - `hold(token, fn)` runs `fn` holding a lock of that token's own, for as
//   long as its withdrawal is being made.
// - `held(token)` says whether some page holds a token's lock now. A
//   reservation whose lock nobody holds belongs to a withdrawal that is
//   over, or to a page that is gone, however long or short a time ago; one
//   whose lock is held is in hand, however slow.
//
// Without a lock manager everything runs unlocked and `held` is absent, and
// a reservation is judged by its age instead ([`RESERVED_MS`]).
export function tokenLocks(locks) {
  if (!locks?.request) return { lock: (fn) => fn(), hold: (_token, fn) => fn(), held: undefined };
  const name = (token) => `glass_withdrawal_token:${String(token).slice(-32)}`;
  return {
    lock: (fn) => locks.request("glass_withdrawal_tokens", fn),
    hold: (token, fn) => locks.request(name(token), fn),
    held: (token) => locks.request(name(token), { ifAvailable: true }, (lock) => lock === null),
  };
}

// How many gates' tokens are kept for one wallet. Saving a post's tokens
// for another gate past this drops used-up gates, the one saved longest ago
// first: those with no unused token and no reservation, which have nothing
// left to give a withdrawal. A gate with an unused token or a reservation
// is never dropped, however many there are: a withdrawal waiting at its
// bridge is finished with that token, and dropping it would send the user
// back to find the post. (Each such gate took a post to earn, so they do
// not pile up unasked.) A used-up gate's tokens come back by claiming its
// post again, and the wallet's own record (`settleTokens`) says which of
// them its withdrawals used.
export const MAX_KEPT_GATES = 8;

// The tokens a post earned, by wallet and by the bridge's gate:
// `{ owner, issuer, epoch, key, post, tokens: [hex], spent, reserved,
// lightning, saved }`, `spent`, `reserved` and `lightning` keyed by token,
// `lightning` marking those good for Lightning only ([`LIGHTNING_ONLY`]),
// `saved` when the post's tokens were last saved. Each wallet's gate (issuer, epoch and token key:
// one bridge's) has a record of its own, under `key` followed by `:` and
// the four of them, so the tokens kept for one bridge are never handed out
// for another's withdrawal, and saving one gate's tokens leaves every other
// gate's, and every other wallet's, as they were: a withdrawal still
// waiting at an earlier bridge keeps the tokens kept for it.
//
// Browsers once kept one record at a time, under `key` itself; that record
// is still read, for its own wallet and gate, until one of its gate is
// written, which moves it to that gate's own record. Tokens kept before the
// gate's key was recorded match on issuer and epoch alone, until then. A
// tab still running the code that kept one record writes only that one,
// which is then read only for a gate with no record of its own: until that
// tab is reloaded, it can be handed a token another tab already took, which
// the bridge refuses as spent before any coin is made.
//
// A token is handed out and counted as used in one step (`take`), before
// anything is done with it, so a page closed while its coin is being made,
// or after the bridge took the claim, does not find the token unused on its
// next load and send a second coin out with it; and two tabs taking under
// one lock are never given the same token. For a withdrawal the token is
// also marked `reserved`, with an ID and the time: whether it went with a withdrawal
// is then the wallet's to say, from its own record of the tokens its
// withdrawals were given (`settleTokens`), and it is given back only when
// the wallet says it went with none. Each token is used or not on its own,
// so one given back is usable again whichever others were handed out since.
export function createWithdrawalTokens({ storage, key = "glass_withdrawal_tokens" }) {
  const prefix = `${key}:`;
  const nameOf = (owner, gate) => prefix + JSON.stringify([owner, gate.issuer, gate.epoch, gate.key ?? null]);
  const map = (value) => (value && typeof value === "object" ? value : {});
  const parse = (name) => {
    try {
      const kept = JSON.parse(storage.getItem(name));
      if (kept && typeof kept === "object" && Array.isArray(kept.tokens)) return { ...kept, spent: map(kept.spent), reserved: map(kept.reserved), lightning: map(kept.lightning) };
    } catch {}
    return null;
  };
  const matches = (kept, owner, gate) => kept?.owner === owner && kept.issuer === gate.issuer && kept.epoch === gate.epoch && (kept.key ?? gate.key) === gate.key;
  // The gate's own record, else the one record browsers once kept, if it is
  // of this wallet and gate (`legacy`).
  const read = (owner, gate) => {
    const own = parse(nameOf(owner, gate));
    if (matches(own, owner, gate)) return own;
    const legacy = parse(key);
    return matches(legacy, owner, gate) ? { ...legacy, legacy: true } : null;
  };
  // A write always goes to the gate's own record. One read from the old
  // single record moves it: the old record is dropped once its gate's own
  // is written, so it no longer stands for the gate with stale marks.
  const write = (owner, gate, { legacy, ...kept }) => {
    storage.setItem(nameOf(owner, gate), JSON.stringify({ ...kept, owner, issuer: gate.issuer, epoch: gate.epoch, key: gate.key }));
    if (legacy) {
      try { storage.removeItem?.(key); } catch {}
    }
  };
  // This wallet's records beyond [`MAX_KEPT_GATES`] are dropped, those
  // saved longest ago first, but only used-up ones: a record with an unused
  // token or a reservation stays. `keep` is the one just saved. Other
  // wallets' records are not looked at. A store that cannot list its keys
  // keeps everything.
  const prune = (owner, keep) => {
    try {
      if (typeof storage.key !== "function" || typeof storage.length !== "number") return;
      const names = [];
      for (let i = 0; i < storage.length; i++) {
        const name = storage.key(i);
        if (name?.startsWith(prefix) && name !== keep) names.push(name);
      }
      const own = names.map((name) => ({ name, kept: parse(name) })).filter(({ kept }) => kept?.owner === owner);
      const usedUp = own
        .filter(({ kept }) => !free(kept).length && !Object.keys(kept.reserved).length)
        .sort((a, b) => (Number(a.kept.saved) || 0) - (Number(b.kept.saved) || 0));
      for (const { name } of usedUp.slice(0, Math.max(0, own.length + 1 - MAX_KEPT_GATES))) storage.removeItem(name);
    } catch {}
  };
  const without = (map, token) => {
    const { [token]: _, ...rest } = map;
    return rest;
  };
  const free = (kept) => kept.tokens.filter((token) => !kept.spent[token]);
  // The unused tokens for a Bitcoin withdrawal, or with `lightning` for a
  // Lightning payment: those good for nothing else come first there.
  const usable = (kept, lightning) => {
    const all = free(kept);
    const plain = all.filter((token) => !kept.lightning[token]);
    return lightning ? [...all.filter((token) => kept.lightning[token]), ...plain] : plain;
  };
  return {
    // How many withdrawals the kept tokens still allow: Bitcoin ones, or
    // with `lightning` Lightning ones.
    left(owner, gate, { lightning = false } = {}) {
      const kept = read(owner, gate);
      return kept ? usable(kept, lightning).length : 0;
    },
    // What stands for `token`'s last use, for `returned` to compare: a new
    // use has another.
    use(owner, gate, token) {
      return read(owner, gate)?.spent[token] ?? null;
    },
    // The post already claimed for this gate, if any: its tokens can be had
    // again from it.
    post(owner, gate) {
      return read(owner, gate)?.post ?? null;
    },
    // Every token the post earned, in the order they are handed out.
    all(owner, gate) {
      return read(owner, gate)?.tokens ?? [];
    },
    // The tokens reserved for a withdrawal nobody has yet said the outcome
    // of: `[{ token, at, id }]`. Older records carry only the timestamp.
    reserved(owner, gate) {
      return Object.entries(read(owner, gate)?.reserved ?? {}).map(([token, reservation]) => ({ ...reservation, token }));
    },
    // Keep what `post` earned. The same post gives the same tokens, so what
    // is known of them is kept across a second claim of it. Another gate's
    // tokens, and another wallet's, are left as they were.
    save(owner, gate, post, tokens, { now = Date.now() } = {}) {
      const kept = read(owner, gate);
      // A gate may issue a different batch size within the same epoch.
      // Every token already issued by this gate keeps its own marks.
      const issued = [...new Set([...tokens, ...(kept?.tokens ?? [])])];
      write(owner, gate, { legacy: kept?.legacy, post, tokens: issued, spent: kept?.spent ?? {}, reserved: kept?.reserved ?? {}, lightning: kept?.lightning ?? {}, saved: now });
      prune(owner, nameOf(owner, gate));
    },
    // Hand out the first unused token, used from this moment, or null when
    // a post is needed. With `reserve` it is for a withdrawal about to be
    // made, which `release` can still undo; without, it is simply used.
    // `lightning` as for `left`.
    take(owner, gate, { reserve = false, lightning = false, now = Date.now() } = {}) {
      const kept = read(owner, gate);
      const token = kept && usable(kept, lightning)[0];
      if (!token) return null;
      const id = newIntentId();
      const reserved = reserve ? { ...kept.reserved, [token]: { at: now, id } } : kept.reserved;
      write(owner, gate, { ...kept, spent: { ...kept.spent, [token]: id }, reserved });
      return token;
    },
    // `token` went nowhere: it is unused again, and unreserved.
    release(owner, gate, token) {
      const kept = read(owner, gate);
      if (kept) write(owner, gate, { ...kept, spent: without(kept.spent, token), reserved: without(kept.reserved, token) });
    },
    // The Lightning payment `token` went with came back: it is unused
    // again, for Lightning only, and unreserved. Nothing if it has been
    // taken since its last use was `use`.
    returned(owner, gate, token, use) {
      const kept = read(owner, gate);
      if (!kept?.tokens.includes(token) || (kept.spent[token] ?? null) !== use) return;
      if (!use && kept.lightning[token]) return;
      write(owner, gate, { ...kept, spent: without(kept.spent, token), reserved: without(kept.reserved, token), lightning: { ...kept.lightning, [token]: true } });
    },
    // `token` went with a withdrawal, or the bridge will not take it: it is
    // used, and no reservation of it is left.
    spend(owner, gate, token) {
      const kept = read(owner, gate);
      if (!kept?.tokens.includes(token)) return;
      write(owner, gate, { ...kept, spent: { ...kept.spent, [token]: kept.spent[token] || true }, reserved: without(kept.reserved, token) });
    },
  };
}

// How long a withdrawal left at its post step is offered again.
export const WITHDRAWAL_DRAFT_MS = 24 * 60 * 60 * 1000;

// The withdrawal a wallet left at the post step (Post on X, Copy text),
// kept in this browser to fill Send in again after the page is reloaded: a
// phone often reloads a tab left for X. One record per wallet, under `key`
// and the wallet's identity (`owner`), `glass_withdrawal_draft:["<owner>"]`,
// so another wallet's is never read: either `{ to, amount }`, a new
// withdrawal's Bitcoin address and amount in sats, or `{ unlock }`, a
// waiting withdrawal's Unlock (its Activity id), with when it was written
// (`at`). Nothing secret, and only a prefill: a later one writes over it,
// and nothing is sent from it without the usual steps. Offered for
// [`WITHDRAWAL_DRAFT_MS`] from when it was written; an expired one is
// ignored, never removed when read (another tab may be writing a new one
// meanwhile), and the next written over it. Storage that refuses is
// ignored: nothing is kept, or nothing dropped.
export function createWithdrawalDrafts({ storage, key = "glass_withdrawal_draft" }) {
  const nameOf = (owner) => `${key}:${JSON.stringify([owner])}`;
  return {
    save(owner, draft, { now = Date.now() } = {}) {
      if (!owner) return;
      const kept = draft.unlock != null ? { unlock: draft.unlock } : { to: draft.to, amount: draft.amount };
      try { storage.setItem(nameOf(owner), JSON.stringify({ ...kept, owner, at: now })); } catch {}
    },
    // The wallet's draft, or null.
    read(owner, { now = Date.now() } = {}) {
      if (!owner) return null;
      let kept;
      try { kept = JSON.parse(storage.getItem(nameOf(owner))); } catch { return null; }
      if (!kept || typeof kept !== "object" || kept.owner !== owner) return null;
      const age = now - Number(kept.at);
      if (!(age >= 0 && age < WITHDRAWAL_DRAFT_MS)) return null;
      if (kept.unlock != null) return { unlock: kept.unlock };
      return typeof kept.to === "string" && kept.to && Number.isSafeInteger(kept.amount) && kept.amount > 0 ? { to: kept.to, amount: kept.amount } : null;
    },
    clear(owner) {
      if (!owner) return;
      try { storage.removeItem(nameOf(owner)); } catch {}
    },
  };
}

// The name a post gives the chain a withdrawal pays on: Bitcoin's own
// only where the network's chain is; a test network is not called mainnet
// in a public post.
export const l1Name = (chain) => (chain === "main" ? "mainnet" : "testnet");

// What the post says by default: "Unshielding to mainnet from
// shielded-0112ab… @ShieldedCSV": what is being done and where to (`l1`),
// this wallet's code, which is how the bridge knows the post is this
// wallet's, then whatever the bridge requires in the post. It names no
// amount: a public post that states one lets anyone match the post to a
// payout of that size, which the blind tokens otherwise keep apart.
export function postText(gate, code, l1 = "mainnet") {
  return [`Unshielding to ${l1} from ${code}`, ...(gate.require ?? [])].join(" ");
}

// X's compose window with the post written: the text can be edited there,
// and only the code and the required words have to survive. It carries no
// link to the wallet site.
export function postIntent(gate, code, l1) {
  const query = new URLSearchParams({ text: postText(gate, code, l1) });
  return `https://x.com/intent/post?${query}`;
}

// Whether `text` is the address of a post on X, as the bridge reads one.
export function isPostAddress(text) {
  return /^https:\/\/(?:www\.|mobile\.)?(?:x|twitter)\.com\/[A-Za-z0-9_]{1,15}\/status\/\d{1,20}(?:[/?#].*)?$/.test(String(text).trim());
}

// Why `sats` cannot be withdrawn under the bridge's `status`, or "".
export function withdrawalRefusal(status, sats, format = String) {
  if (!status) return "";
  if (sats < status.min_value) return `Withdraw at least ${format(status.min_value)}`;
  if (status.max_value != null && sats > status.max_value) return `Withdraw at most ${format(status.max_value)} at a time`;
  return "";
}

// Why no withdrawal can start at `now` (milliseconds since the epoch) under
// the withdrawal window a status names (`opens` and `closes`, the first and
// last days new withdrawals are taken, as YYYY-MM-DD in UTC; the bridge's and
// the Lightning payout service's statuses both name it), or "" when it can.
// The wallet refuses such a withdrawal before any coin is made, and the
// bridge or the service decides by its own clock.
export function withdrawalWindowNotice(status, now = Date.now()) {
  const today = new Date(now).toISOString().slice(0, 10);
  const day = (date) => new Date(`${date}T00:00:00Z`).toLocaleDateString("en-GB", { day: "numeric", month: "long", year: "numeric", timeZone: "UTC" });
  if (status?.opens && today < status.opens) return `Withdrawals open ${day(status.opens)}`;
  if (status?.closes && today > status.closes) return `Withdrawals closed on ${day(status.closes)}`;
  return "";
}

// What a Bitcoin withdrawal of `sats` to an address of script type `type`
// is shown of its network fee under the bridge's `status`, or "" when the
// bridge names no fee for that type. The bridge's figure (`status.fees`) is
// a payout of one input and no change; one needing more inputs pays more,
// so it is only ever "about".
export function withdrawalFee(status, type, sats, format = String) {
  const fee = type ? status?.fees?.[type] : undefined;
  if (typeof fee !== "number") return "";
  if (!(sats > fee)) return `Network fee about ${format(fee)}`;
  return `Network fee about ${format(fee)} · the address receives about ${format(sats - fee)}`;
}

// Whether a withdrawal in `state` still has something to hear from the
// bridge, or a claim to make.
export const unsettledWithdrawal = (state) => state === "unclaimed" || state === "acknowledged";
// Whether a withdrawal in `state` was given up on by the bridge but can
// still be claimed again: an expired or rejected attempt is replaced by a
// later one, and a replacement that failed for a passing reason (the bridge
// or the publisher out of reach) leaves the outcome recorded as it was.
export const retryableWithdrawal = (state) => state === "expired" || state === "rejected";

// How often the bridge is asked about unsettled withdrawals, and how often
// an expired or rejected one is claimed again.
export const WITHDRAWAL_CHECK_MS = 20 * 1000;
export const WITHDRAWAL_RETRY_MS = 5 * 60 * 1000;

// Whether to ask the bridge now, given the wallet's withdrawal `states` and
// when it was last asked (`checked`) and last asked for the sake of an
// expired or rejected one (`retried`), all in milliseconds. Unsettled
// withdrawals are followed closely; expired and rejected ones are tried
// again too, less often, so one that failed while the bridge was away is
// not left for good.
export function withdrawalCheckDue(states, now, { checked = 0, retried = 0 } = {}) {
  if (states.some((w) => unsettledWithdrawal(w.state))) return now - checked >= WITHDRAWAL_CHECK_MS;
  return states.some((w) => retryableWithdrawal(w.state)) && now - retried >= WITHDRAWAL_RETRY_MS;
}

// Bring the kept tokens in line with the wallet's own record. `used(token)`
// asks the wallet whether the token was ever given to one of its
// withdrawals, which it remembers for good and a restore brings back.
// `lock` and `held` are the tabs' locks ([`tokenLocks`]).
//
// A token the wallet used is used here, reserved or not: that is how a
// restored browser, which claims its post again and knows nothing of what
// was spent, learns it. One whose Lightning payment came back
// ([`LIGHTNING_ONLY`]) is unused again, for Lightning, unless it was taken
// for another payment while the wallet was asked, or is reserved: a
// reservation in hand may be the next payment, not recorded yet. A reservation the wallet knows nothing of was a
// withdrawal that made no coin, and its token is given back once nobody is
// making that withdrawal any more: no page holds the token's lock. A slow
// withdrawal keeps its token for as long as it takes; a closed page gives
// its token back at once. Another tab's withdrawals change neither answer:
// each is asked about its own token.
//
// A reservation is given back on what the wallet says after it was seen
// idle, never on an earlier answer: a page can give the token to a
// withdrawal and close before saying so here, and an answer from before
// that would give back a token the wallet has since recorded. So the idle
// reservations are noted first, the wallet is asked about each, and each is
// given back only if the same reservation is still idle. A fresh ID
// distinguishes reservations even within one clock tick. A legacy record
// without an ID can still settle, and any new reservation will have an ID.
export async function settleTokens({ tokens, owner, gate, used, lock = (fn) => fn(), held, now = Date.now() }) {
  const settle = (went, token, use) => (went === LIGHTNING_ONLY ? tokens.returned(owner, gate, token, use) : tokens.spend(owner, gate, token));
  for (const token of tokens.all(owner, gate)) {
    const use = tokens.use(owner, gate, token);
    const went = await used(token);
    if (went) await lock(() => (went === LIGHTNING_ONLY && tokens.reserved(owner, gate).some((r) => r.token === token) ? undefined : settle(went, token, use)));
  }
  const idle = async ({ token, at }) => !(held ? await held(token) : now - at < RESERVED_MS);
  const reservations = () => tokens.reserved(owner, gate);
  // Under the tabs' lock, so no page is between taking a token and taking
  // hold of it while its reservation is looked at.
  const seen = await lock(async () => {
    const out = [];
    for (const reservation of reservations()) if (await idle(reservation)) out.push(reservation);
    return out;
  });
  for (const { token, at, id } of seen) {
    // Whoever reserved it is gone, so what the wallet says now is final for
    // this reservation.
    const use = tokens.use(owner, gate, token);
    const went = await used(token);
    await lock(async () => {
      const still = reservations().find((r) => r.token === token && r.id === id && r.at === at);
      if (!still) return;
      if (went) settle(went, token, use);
      else if (await idle(still)) tokens.release(owner, gate, token);
    });
  }
}

// Take the gate's next unused token, reserved, and take hold of its own
// lock, in one step under the tabs' lock: from then until `over()` is
// called the token is visibly in hand, so nothing gives its reservation
// back meanwhile (`settleTokens`), and its gate's record, holding a
// reservation, is not dropped for newer gates. `{ token, over }`, `token`
// null when none is left.
async function takeInHand({ tokens, owner, gate, lock, hold, lightning = false }) {
  let done = () => {};
  let holding = Promise.resolve();
  const token = await lock(async () => {
    const taken = tokens.take(owner, gate, { reserve: true, lightning });
    if (!taken) return null;
    await new Promise((got) => {
      holding = Promise.resolve(hold(taken, () => {
        got();
        return new Promise((over) => { done = over; });
      })).catch(() => {});
      // A lock that cannot be had must not hang the attempt.
      holding.then(got);
    });
    return taken;
  });
  return { token, over: async () => { done(); await holding; } };
}

// What a failed withdrawal made, as the wallet says for this one attempt
// (`paymentOutcome`, carried by `withdraw`): "made", "not-made", or
// "unknown" where it could not say (its answer was lost, or the turn failed
// after it was asked). Never inferred from a payment id or the history: a
// coin made and then not reported still stands, and a payment another tab
// made meanwhile is not this one's. A failure that says nothing is unknown.
const outcomeOf = (error) => (["made", "not-made", "unknown"].includes(error?.paymentOutcome) ? error.paymentOutcome : "unknown");

// Make a withdrawal, at a bridge with a post gate with the next kept token
// the bridge will take. `withdraw(token)` makes it; `used(token)` asks the
// wallet whether the token was given to one of its withdrawals; `lock(fn)`
// runs `fn` alone among this browser's tabs.
//
// The token is taken, on disk, before the coin is made. A token the bridge
// refuses when the wallet asks it, before any coin is made (`tokenRefused`),
// is passed over for the next: that is how a browser that does not know
// which tokens are spent finds an unspent one without spending anything.
// With none left, nothing is made (`noTokens`). `hold(token, fn)` keeps the
// token's own lock for the length of the attempt ([`tokenLocks`]).
//
// Any other failure is thrown on with `withdrawalOutcome` (and
// `withdrawalMade`, whether it is "made"), for the caller to show a failure,
// follow the payment, or, where it is "unknown", offer nothing again: a
// second attempt could pay twice. The token went with a coin made. For one
// not made, the wallet is asked about this token alone, and it is given
// back when the wallet knows of no withdrawal with it; it stays taken if the
// wallet cannot be asked. For one whose outcome is unknown the token stays
// reserved: `settleTokens` settles it from the stored wallet once nobody
// holds it.
//
// `verify` is for a withdrawal that may have gone without the token it was
// handed (a Lightning payment found already made, or retried with the token
// first recorded with it): the wallet is asked which it was, and a token it
// did not use is given back. `lightning` is for a Lightning payment, which
// can also take the token of one that came back ([`LIGHTNING_ONLY`]).
export async function withdrawWithTokens({ withdraw, used, tokens, owner, gate, lock = (fn) => fn(), hold = (_token, fn) => fn(), verify = false, lightning = false }) {
  const failed = (error, outcome) => {
    if (error && typeof error === "object" && Object.isExtensible(error)) Object.assign(error, { withdrawalOutcome: outcome, withdrawalMade: outcome === "made" });
    return error;
  };
  if (!gate) {
    try {
      return await withdraw(null);
    } catch (e) {
      throw failed(e, outcomeOf(e));
    }
  }
  for (;;) {
    const { token, over } = await takeInHand({ tokens, owner, gate, lock, hold, lightning });
    if (!token) throw failed(Object.assign(new Error("This post's withdrawals are used up"), { noTokens: true }), "not-made");
    // The token store is this browser's bookkeeping: a write to it that
    // fails never stands in for what the wallet said. The token stays
    // reserved then, for `settleTokens` to settle from the wallet's record.
    // Each write is made under the tabs' lock, as every write to a gate's
    // record is: it reads the record and writes it back whole, and another
    // tab taking a token of the same gate in between would be undone.
    const keep = async (write) => { try { await lock(write); } catch {} };
    const use = tokens.use(owner, gate, token);
    // By what the wallet says of the token: with none of its withdrawals,
    // with one, or with Lightning payments that came back.
    const settle = (went) => keep(() => {
      if (went === false) tokens.release(owner, gate, token);
      else if (went === LIGHTNING_ONLY) tokens.returned(owner, gate, token, use);
      else tokens.spend(owner, gate, token);
    });
    try {
      const result = await withdraw(token);
      await settle(verify ? await used(token).catch(() => true) : true);
      return result;
    } catch (e) {
      const outcome = outcomeOf(e);
      if (e?.tokenRefused && outcome === "not-made") {
        // Refused for a Bitcoin withdrawal, it may be good for Lightning.
        const went = lightning ? true : await used(token).catch(() => true);
        await settle(went === LIGHTNING_ONLY ? went : true);
        continue;
      }
      if (outcome === "made") {
        await keep(() => tokens.spend(owner, gate, token));
        throw failed(e, outcome);
      }
      if (outcome === "unknown") throw failed(e, outcome);
      const went = await used(token).catch(() => null);
      if (went !== null) await settle(went);
      throw failed(e, outcome);
    } finally {
      await over();
    }
  }
}

// Ask the bridges about every withdrawal and make the claims they do not
// hold (`list`), then hand kept tokens to each one whose own its bridge
// refused. `tokens` is the token store; `lock(fn)` runs `fn` alone among
// this browser's tabs.
//
// A token is of one bridge's gate, and a withdrawal's claim goes to the
// bridge it was made for (its `bridge`), which need not be the one the
// network names now. So each waiting withdrawal is given only tokens kept
// for its own bridge's gate: `gate(withdrawal)` gives `{ gate, owner }` for
// those, or null at a bridge with no gate, and a bridge that cannot be
// asked is passed over like one with no gate; `list(token, id)` offers
// `token` to withdrawal `id` alone. One with no tokens kept for its gate
// stays waiting (`needs_token`) and costs nothing.
//
// The gate is asked for each waiting withdrawal, not once for its bridge's
// address: the answer is also the wallet's check that the bridge still
// reports the key kept with that withdrawal, and two withdrawals at one
// address can have been made under different keys. One refused there
// leaves the other its tokens.
//
// A token the wallet gives a withdrawal stays with that withdrawal whatever
// the bridge answers, so it is taken, on disk, before it is offered. It is
// taken as a withdrawal's is: reserved, and its own lock held
// (`hold(token, fn)`, [`tokenLocks`]) until the wallet has answered. The
// answer settles it: used when the wallet gave it to the withdrawal, given
// back when it did not. Until then the reservation keeps the gate's record,
// with its post, from being dropped for a newer gate's, though this may be
// the gate's last token. A page closed in between, or a wallet that does
// not answer, leaves it reserved, and `settleTokens` settles it from the
// wallet's own record once nobody holds it. That is also what gets past
// tokens spent before this browser knew of them: each one the bridge
// refuses as spent is passed over for the next, until one is taken or none
// is left.
export async function claimWithdrawals({ list, gate, tokens, lock = (fn) => fn(), hold = (_token, fn) => fn() }) {
  let withdrawals = await list();
  const passed = new Set();
  for (;;) {
    const waiting = withdrawals.find((w) => w.needs_token && !passed.has(w.id));
    if (!waiting) return withdrawals;
    passed.add(waiting.id);
    const kept = await Promise.resolve().then(() => gate(waiting)).catch(() => null);
    if (!kept) continue;
    for (;;) {
      const { token, over } = await takeInHand({ tokens, owner: kept.owner, gate: kept.gate, lock, hold });
      if (!token) break;
      let now;
      try {
        withdrawals = await list(token, waiting.id);
        now = withdrawals.find((w) => w.id === waiting.id);
        // Under the tabs' lock, as every write to the gate's record is.
        const tried = now?.token_tried;
        await lock(() => (tried ? tokens.spend(kept.owner, kept.gate, token) : tokens.release(kept.owner, kept.gate, token)));
      } finally {
        await over();
      }
      if (!now?.token_tried || !now.needs_token) break;
    }
  }
}

// A withdrawal's line in Activity, by where its claim stands.
export const WITHDRAWAL_LABELS = {
  unclaimed: "Withdrawing",
  acknowledged: "Withdrawing",
  payout_recorded: "Payout recorded",
  expired: "Withdrawal expired",
  rejected: "Withdrawal rejected",
};
export const WITHDRAWAL_MEMOS = {
  // The coin is spent and the bridge has not yet confirmed it has the
  // payout request; Activity keeps sending it.
  unclaimed: "Requesting the Bitcoin payout",
  acknowledged: "Waiting for the Bitcoin payout",
  payout_recorded: "",
  expired: "The payment did not land in time; trying again",
  rejected: "The bridge could not pay this; trying again",
};

export const withdrawalLabel = (withdrawal) => WITHDRAWAL_LABELS[withdrawal.state] ?? "Withdrawing";

export const withdrawalMemo = (withdrawal) => WITHDRAWAL_MEMOS[withdrawal.state] ?? "";

// What Send warns of a Bitcoin address the wallet has already withdrawn to.
export const ADDRESS_USED_WARNING = "You already withdrew to this address. Payouts are public on Bitcoin, so the two can be linked.";
