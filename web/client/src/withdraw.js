// Withdrawing to Bitcoin from Send (web/README.md, Withdraw): what is kept
// in this browser for it, and the words shown. The wallet (client-wallet.js)
// does the withdrawing; main.jsx draws it.
//
// A bridge with a post gate admits each new withdrawal with one token, and a
// public post on X earns a batch of them. The tokens derive from the seed
// and the bridge answers the same post with the same tokens every time, so
// all this browser has to keep is the post's address and how many of its
// tokens it has used.

// The wallet's side of withdrawals, each operation bound to one wallet.
// `serialized(fn)` runs `fn` in the wallet's turn, under the lock the
// browser's tabs share; `requireWallet()` is the wallet installed now.
//
// A turn can wait behind another tab's restore, and the wallet installed
// when it runs is then not the one the user was looking at when they slid:
// a withdrawal confirmed for one wallet would spend another's coins. So
// `status` answers with the identity of the wallet that gave it (`owner`),
// in the same turn, and every other operation names the owner it is for and
// checks it inside its turn, refusing (`walletReplaced`) before it touches
// the wallet if another is installed. The identity derives from the seed,
// so the same wallet restored again is still the owner.
export function createWithdrawals({ serialized, requireWallet, available, chain, bridge }) {
  const bound = (owner, fn) => serialized(() => {
    const wallet = requireWallet();
    if (typeof owner !== "string" || !owner || wallet.identity() !== owner) {
      throw Object.assign(new Error("This wallet was replaced"), { walletReplaced: true });
    }
    return fn(wallet);
  });
  return {
    available,
    // The bridge's URL, which resolves Lightning addresses.
    bridge,
    // What a post calls the chain withdrawals pay on.
    l1: l1Name(chain),
    // Whether `to` is a Bitcoin address of this network's chain: the same
    // for every wallet of the network.
    isAddress: (to) => serialized(() => requireWallet().is_l1_address(String(to))),
    // Whether the wallet has already withdrawn to the Bitcoin address `to`.
    // It refuses a second withdrawal to one unless told to reuse it: payouts
    // are public on Bitcoin, and two to one address are linked there.
    addressUsed: (to) => serialized(() => requireWallet().withdrawal_address_used(String(to))),
    // Parse the actual BOLT11 destination, independently of Glass requests.
    invoice: (to, network) => serialized(() => requireWallet().parse_lightning_invoice(String(to), network)),
    // What the bridge pays, its post gate, this wallet's post code, and
    // `owner`, the wallet the rest is to be asked of.
    status: () => serialized(async () => {
      const wallet = requireWallet();
      const owner = wallet.identity();
      return { ...(await wallet.bridge_status()), owner };
    }),
    // Claim the post at `post` for the gate's tokens.
    tokens: (owner, gate, post) => bound(owner, (wallet) => wallet.withdrawal_tokens(gate, post)),
    // Spend a coin to the bridge for `to`. The claim is made at once when
    // the receipt is held; `list` makes it later otherwise. `reuse` is the
    // user's choice, after Send's warning, to withdraw to a Bitcoin address
    // the wallet has withdrawn to before; without it the wallet refuses one.
    withdraw: (owner, to, sats, token, reuse = false) => bound(owner, (wallet) => wallet.withdraw(String(to), BigInt(sats), token ?? undefined, 0, reuse === true)),
    // Every withdrawal after asking the bridge about each and claiming any
    // not with it, with `token` for one whose own was refused.
    list: (owner, token) => bound(owner, (wallet) => wallet.withdrawals(token ?? undefined)),
    // Where each withdrawal stands as the wallet last recorded it, every
    // one of them and without asking the bridge: `[{ id, state }]`.
    states: (owner) => bound(owner, (wallet) => wallet.withdrawal_states()),
    // Whether `token` was ever given to one of this wallet's withdrawals.
    used: (owner, token) => bound(owner, (wallet) => wallet.withdrawal_token_used(token)),
    // The wallet installed now.
    owner: () => serialized(() => requireWallet().identity()),
  };
}

// Where the browser has no locks to tell by: how long a token reserved for
// a withdrawal is left alone by anything but the withdrawal itself.
export const RESERVED_MS = 2 * 60 * 1000;

// The locks the kept tokens are handled under, from the browser's lock
// manager (`navigator.locks`), which every tab of the site shares and which
// lets go of a lock when its page closes.
//
// - `lock(fn)` runs `fn` alone among the tabs: taking a token, and deciding
//   reservations, are done under it.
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

// The tokens a post earned, by wallet and by the bridge's gate:
// `{ owner, issuer, epoch, post, tokens: [hex], spent, reserved }`, `spent`
// and `reserved` keyed by token. Another wallet, or another epoch of the
// bridge, starts empty.
//
// A token is handed out and counted as used in one step (`take`), before
// anything is done with it, so a page closed while its coin is being made,
// or after the bridge took the claim, does not find the token unused on its
// next load and send a second coin out with it; and two tabs taking under
// one lock are never given the same token. For a withdrawal the token is
// also marked `reserved`, with the time: whether it went with a withdrawal
// is then the wallet's to say, from its own record of the tokens its
// withdrawals were given (`settleTokens`), and it is given back only when
// the wallet says it went with none. Each token is used or not on its own,
// so one given back is usable again whichever others were handed out since.
export function createWithdrawalTokens({ storage, key = "glass_withdrawal_tokens" }) {
  const read = (owner, gate) => {
    try {
      const kept = JSON.parse(storage.getItem(key));
      if (kept?.owner === owner && kept.issuer === gate.issuer && kept.epoch === gate.epoch && Array.isArray(kept.tokens)) {
        const map = (value) => (value && typeof value === "object" ? value : {});
        return { ...kept, spent: map(kept.spent), reserved: map(kept.reserved) };
      }
    } catch {}
    return null;
  };
  const write = (kept) => storage.setItem(key, JSON.stringify(kept));
  const without = (map, token) => {
    const { [token]: _, ...rest } = map;
    return rest;
  };
  const free = (kept) => kept.tokens.filter((token) => !kept.spent[token]);
  return {
    // How many withdrawals the kept tokens still allow.
    left(owner, gate) {
      const kept = read(owner, gate);
      return kept ? free(kept).length : 0;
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
    // of: `[{ token, at }]`.
    reserved(owner, gate) {
      return Object.entries(read(owner, gate)?.reserved ?? {}).map(([token, { at }]) => ({ token, at }));
    },
    // Keep what `post` earned. The same post gives the same tokens, so what
    // is known of them is kept across a second claim of it.
    save(owner, gate, post, tokens) {
      const kept = read(owner, gate);
      const same = kept && kept.tokens.join() === tokens.join();
      write({ owner, issuer: gate.issuer, epoch: gate.epoch, post, tokens, spent: same ? kept.spent : {}, reserved: same ? kept.reserved : {} });
    },
    // Hand out the first unused token, used from this moment, or null when
    // a post is needed. With `reserve` it is for a withdrawal about to be
    // made, which `release` can still undo; without, it is simply used.
    take(owner, gate, { reserve = false, now = Date.now() } = {}) {
      const kept = read(owner, gate);
      const token = kept && free(kept)[0];
      if (!token) return null;
      write({ ...kept, spent: { ...kept.spent, [token]: true }, reserved: reserve ? { ...kept.reserved, [token]: { at: now } } : kept.reserved });
      return token;
    },
    // `token` went nowhere: it is unused again, and unreserved.
    release(owner, gate, token) {
      const kept = read(owner, gate);
      if (kept) write({ ...kept, spent: without(kept.spent, token), reserved: without(kept.reserved, token) });
    },
    // `token` went with a withdrawal, or the bridge will not take it: it is
    // used, and no reservation of it is left.
    spend(owner, gate, token) {
      const kept = read(owner, gate);
      if (!kept?.tokens.includes(token)) return;
      write({ ...kept, spent: { ...kept.spent, [token]: true }, reserved: without(kept.reserved, token) });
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
// and only the code and the required words have to survive.
export function postIntent(gate, code, site, l1) {
  const query = new URLSearchParams({ text: postText(gate, code, l1) });
  if (site) query.set("url", site);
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

// Whether a withdrawal in `state` still has something to hear from the
// bridge, or a claim to make.
export const unsettledWithdrawal = (state) => state === "unclaimed" || state === "acknowledged" || state === "lightning_pending";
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
// was spent, learns it. A reservation the wallet knows nothing of was a
// withdrawal that made no coin, and its token is given back once nobody is
// making that withdrawal any more: no page holds the token's lock. A slow
// withdrawal keeps its token for as long as it takes; a closed page gives
// its token back at once. Another tab's withdrawals change neither answer:
// each is asked about its own token.
export async function settleTokens({ tokens, owner, gate, used, lock = (fn) => fn(), held, now = Date.now() }) {
  for (const token of tokens.all(owner, gate)) {
    if (await used(token)) tokens.spend(owner, gate, token);
  }
  // Under the tabs' lock, so no page is between taking a token and taking
  // hold of it while its reservation is looked at.
  await lock(async () => {
    for (const { token, at } of tokens.reserved(owner, gate)) {
      const inHand = held ? await held(token) : now - at < RESERVED_MS;
      if (!inHand) tokens.release(owner, gate, token);
    }
  });
}

// Whether a failed withdrawal made its coin: the wallet names the payment
// in every error it raises once the withdrawal is in it (`withdrawalId`).
// This is about the one attempt, so a payment another tab of the wallet
// made meanwhile neither hides a failure that made nothing nor is taken
// for this one's coin.
const madeCoin = (error) => error?.withdrawalId != null;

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
// Any other failure is thrown on with `withdrawalMade` saying whether this
// attempt's coin was made, for the caller to show a failure or follow the
// payment. The token went with the coin if so. If not, the wallet is asked
// about this token alone, and it is given back when the wallet knows of no
// withdrawal with it; it stays taken if the wallet cannot be asked. When
// the wallet could not tell from storage whether the coin was kept
// (`reviewPayment`), the token stays reserved: `settleTokens` settles it
// from the stored wallet once nobody holds it.
export async function withdrawWithTokens({ withdraw, used, tokens, owner, gate, lock = (fn) => fn(), hold = (_token, fn) => fn() }) {
  const failed = (error, made) => {
    if (error && typeof error === "object") error.withdrawalMade = made;
    return error;
  };
  if (!gate) {
    try {
      return await withdraw(null);
    } catch (e) {
      throw failed(e, madeCoin(e));
    }
  }
  for (;;) {
    // The token is taken, and its own lock taken hold of, in one step under
    // the tabs' lock: from then until this attempt is over the token is
    // visibly in hand, so nothing gives its reservation back meanwhile.
    let done = () => {};
    let holding = Promise.resolve();
    const token = await lock(async () => {
      const taken = tokens.take(owner, gate, { reserve: true });
      if (!taken) return null;
      await new Promise((got) => {
        holding = Promise.resolve(hold(taken, () => {
          got();
          return new Promise((over) => { done = over; });
        })).catch(() => {});
        // A lock that cannot be had must not hang the withdrawal.
        holding.then(got);
      });
      return taken;
    });
    if (!token) throw failed(Object.assign(new Error("This post's withdrawals are used up"), { noTokens: true }), false);
    try {
      const result = await withdraw(token);
      tokens.spend(owner, gate, token);
      return result;
    } catch (e) {
      if (e?.tokenRefused) {
        tokens.spend(owner, gate, token);
        continue;
      }
      if (e?.reviewPayment && !madeCoin(e)) throw failed(e, false);
      const went = madeCoin(e) ? true : await used(token).catch(() => null);
      if (went === true) tokens.spend(owner, gate, token);
      else if (went === false) tokens.release(owner, gate, token);
      throw failed(e, went === true);
    } finally {
      done();
      await holding;
    }
  }
}

// Ask the bridge about every withdrawal and make the claims it does not
// hold (`list`), then hand a kept token to each one whose own the bridge
// refused, one token a pass. `gate` gives `{ gate, owner }` for the kept
// tokens, or null at a bridge with no gate; `tokens` is the token store;
// `lock(fn)` runs `fn` alone among this browser's tabs.
//
// A token the wallet gives a withdrawal stays with that withdrawal whatever
// the bridge answers, so it is taken, on disk, before it is offered, and
// given back only when the answer says no withdrawal was given it. A page
// closed in between leaves it used. That is also what gets past tokens
// spent before this browser knew of them: each one the bridge refuses as
// spent is passed over for the next, until one is taken or none is left.
export async function claimWithdrawals({ list, gate, tokens, lock = (fn) => fn() }) {
  let withdrawals = await list();
  if (!withdrawals.some((w) => w.needs_token)) return withdrawals;
  const kept = await gate();
  if (!kept) return withdrawals;
  while (withdrawals.some((w) => w.needs_token)) {
    const token = await lock(() => tokens.take(kept.owner, kept.gate));
    if (!token) break;
    withdrawals = await list(token);
    if (!withdrawals.some((w) => w.token_tried)) {
      tokens.release(kept.owner, kept.gate, token);
      break;
    }
  }
  return withdrawals;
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

// This only chooses the parser; the wallet validates the signed invoice.
export const isLightningInvoice = (text) => /^(?:lightning:)?ln(?:bc|tb)/i.test(String(text).trim());

export function withdrawalLabel(withdrawal) {
  if (withdrawal.state === "paid" && withdrawal.kind === "lightning") return "Withdrawn to Lightning";
  if (withdrawal.state === "lightning_pending") return withdrawal.reason ? "Lightning unpaid" : "Withdrawing to Lightning";
  return WITHDRAWAL_LABELS[withdrawal.state] ?? "Withdrawing";
}

export function withdrawalMemo(withdrawal) {
  if (withdrawal.state === "lightning_pending") return withdrawal.reason || "Waiting for the Lightning payment";
  const memo = WITHDRAWAL_MEMOS[withdrawal.state] ?? "";
  return withdrawal.kind === "lightning" ? memo.replace("Bitcoin", "Lightning") : memo;
}

// Lightning addresses (LUD-16): `name@domain`, or `lightning:name@domain`,
// paid through the domain's LNURL-pay service (LUD-06). The bridge pays
// only a signed BOLT11 invoice, which the claim commits to before the coin
// is spent, so at confirmation the wallet gets an invoice of exactly the
// chosen amount and withdraws to that, as to a pasted invoice.
//
// The bridge asks the service on the wallet's behalf (`GET
// /lightning/address/…`, API.md): a browser can read a service only when
// its CORS headers are valid, and lnurl.mutinynet.com sends
// `Access-Control-Allow-Origin` twice, which browsers reject. The bridge
// sees the invoice either way, when it checks it before the coin is made.
// What it relays is checked here again: the invoice by the wallet's own
// check, its amount, and its description hash against the metadata.

const LIGHTNING_ADDRESS = /^(?:lightning:)?([a-z0-9\-_.+]+)@((?:[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.)+[a-z]{2,63})$/i;

// The address `text` names, lower-cased, or null.
export function lightningAddress(text) {
  const match = LIGHTNING_ADDRESS.exec(String(text ?? "").trim());
  return match ? `${match[1]}@${match[2]}`.toLowerCase() : null;
}

const ADDRESS_TIMEOUT_MS = 30 * 1000;

// GET `path` of the bridge at `bridge`: its JSON, or its refusal's text.
async function bridgeGet(bridge, path, fetch) {
  let response;
  try {
    response = await fetch(`${String(bridge).replace(/\/+$/, "")}${path}`, {
      headers: { accept: "application/json" },
      // An invoice is single-use: never one a cache kept for another
      // wallet asking the same amount of the same address.
      cache: "no-store",
      signal: globalThis.AbortSignal?.timeout?.(ADDRESS_TIMEOUT_MS),
    });
  } catch {
    throw new Error("The bridge cannot be reached");
  }
  if (!response.ok) {
    const reason = await response.text().catch(() => "");
    throw new Error(reason.slice(0, 300) || "The bridge cannot be reached");
  }
  const body = await response.json().catch(() => null);
  if (!body || typeof body !== "object") throw new Error("The bridge answered with nothing usable");
  return body;
}

const addressPath = (name) => `/lightning/address/${encodeURIComponent(name)}`;

// What `address`'s LNURL-pay service takes, through the bridge at
// `bridge`: `{ address, min_msat, max_msat, metadata, description }`.
// Throws, with a reason to show, when it does not resolve.
export async function resolveLightningAddress(address, { bridge, fetch = globalThis.fetch } = {}) {
  const name = lightningAddress(address);
  if (!name) throw new Error("Not a Lightning address");
  const { min_msat, max_msat, metadata } = await bridgeGet(bridge, addressPath(name), fetch);
  if (!Number.isSafeInteger(min_msat) || !Number.isSafeInteger(max_msat) || min_msat < 1 || max_msat < min_msat || typeof metadata !== "string") {
    throw new Error(`${name} is not a Lightning address this wallet can pay`);
  }
  let description = "";
  try {
    description = JSON.parse(metadata).find((entry) => entry?.[0] === "text/plain")?.[1] ?? "";
  } catch {}
  return { address: name, min_msat, max_msat, metadata, description: String(description) };
}

// The whole sats `payee` (as `resolveLightningAddress` gives) takes:
// `{ min, max }`, `min > max` when it takes none.
export const lightningAddressLimits = (payee) => ({ min: Math.ceil(payee.min_msat / 1000), max: Math.floor(payee.max_msat / 1000) });

// Why `sats` cannot be sent to `payee`, or "".
export function lightningAddressRefusal(payee, sats, format = String) {
  if (!payee?.address) return "";
  const { min, max } = lightningAddressLimits(payee);
  if (min > max) return `${payee.address} takes no whole-sat amount`;
  if (sats < min) return `${payee.address} takes at least ${format(min)}`;
  if (sats > max) return `${payee.address} takes at most ${format(max)}`;
  return "";
}

// The amounts a withdrawal to `payee` can be under the bridge's `status`
// too: `{ min, max }`.
export function lightningAddressRange(status, payee) {
  const { min, max } = lightningAddressLimits(payee);
  const ceiling = status?.max_value;
  return { min: Math.max(min, status?.min_value ?? 0), max: ceiling == null ? max : Math.min(max, ceiling) };
}

const hex = (bytes) => [...new Uint8Array(bytes)].map((b) => b.toString(16).padStart(2, "0")).join("");

// An invoice of exactly `sats` from `address`'s service, through the bridge
// at `bridge`, checked here: `parse(invoice)` is the wallet's own invoice
// check (signature, network, lifetime: `withdrawals.invoice`), and the
// invoice must name exactly `sats`, come with the very `metadata` the
// payer was shown and confirmed (`resolveLightningAddress`; its
// description among it) and, when it commits to a description by hash,
// commit to that metadata (LUD-06). Payment details changed since are
// refused (`payeeChanged`), to be shown and confirmed again. Returns the
// canonical invoice to withdraw to. Nothing is spent here; the wallet and
// the bridge check the invoice again before the coin is made.
export async function invoiceForLightningAddress(address, sats, { bridge, parse, metadata: confirmed, fetch = globalThis.fetch, subtle = globalThis.crypto?.subtle } = {}) {
  const name = lightningAddress(address);
  if (!name) throw new Error("Not a Lightning address");
  if (typeof confirmed !== "string") throw new Error(`${name}'s payment details were not confirmed`);
  const { invoice, metadata } = await bridgeGet(bridge, `${addressPath(name)}/invoice/${sats}`, fetch);
  if (typeof invoice !== "string" || typeof metadata !== "string") throw new Error(`${name} sent no invoice`);
  if (metadata !== confirmed) {
    throw Object.assign(new Error(`${name} changed its payment details since you confirmed. Nothing was sent; check them and slide again`), { payeeChanged: true });
  }
  const info = await parse(invoice);
  if (info.amount_msat == null || Number(info.amount_msat) !== sats * 1000) throw new Error(`${name} sent an invoice for another amount`);
  if (info.description_hash) {
    const digest = hex(await subtle.digest("SHA-256", new TextEncoder().encode(metadata)));
    if (digest !== String(info.description_hash).toLowerCase()) throw new Error(`${name} sent an invoice for another payee`);
  }
  return info.invoice;
}

// What Send warns of a Bitcoin address the wallet has already withdrawn to.
export const ADDRESS_USED_WARNING = "You already withdrew to this address. Payouts are public on Bitcoin, so the two can be linked.";

// What Withdraw asks for when it has no destination.
export const WITHDRAW_PROMPT = "Enter a Bitcoin address, Lightning invoice or Lightning address";
