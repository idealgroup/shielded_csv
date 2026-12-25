// Paying Lightning from Send (web/README.md, Lightning): through the
// network's payout service, as an ordinary Glass payment to the service's
// standing request with the payout's instructions sealed with the coin
// (docs/wallet.md, Lightning payments). The service pays the Lightning
// address or invoice within seconds of holding the coin, or returns the coin
// once Lightning has kept failing. No claim at the bridge is made. Where the
// service's terms say `token_required` the payment takes a withdrawal token
// of the bridge's gate, from the same kept tokens as a Bitcoin withdrawal's
// (withdraw.js, `withdrawWithTokens`); elsewhere it takes none. The wallet
// (client-wallet.js) makes the payment; main.jsx draws it.

import { isRestarting, restartingError } from "./maintenance.js";
import { ownerOf, requireView } from "./wallet-view.js";

// How long a lookup of the Lightning payout service (its terms, an
// address's) is waited for before it is given up as unanswered.
export const LIGHTNING_LOOKUP_MS = 30 * 1000;

// `ask()`, or a refusal once `ms` have passed without its answer. An answer,
// or a failure, that comes later is ignored: nothing waits on it any more.
function lookup(ask, ms) {
  let timer;
  const deadline = new Promise((_, reject) => {
    timer = setTimeout(() => reject(new Error("The Lightning payout service did not answer")), ms);
  });
  return Promise.race([Promise.resolve().then(ask), deadline]).finally(() => clearTimeout(timer));
}

// The wallet's side of Lightning, each payment bound to one wallet, as
// withdrawals' are (`createWithdrawals`): `terms` answers with the view of
// the turn that gave them (wallet-view.js), and every operation of the
// wallet's own takes the view it is for and runs through `bound`, which
// refuses (`walletChanged`) before it touches the wallet if another is
// installed, another copy of the same seed included. `attempt(view, call)`
// is the wallet driver's: `call(wallet)` in that wallet's turn, its failure
// carrying what it made (`paymentOutcome`). `viewOf(wallet)` is the view of
// the wallet open, read inside a turn.
// `rails` says whether Withdraw is offered (withdraw.js,
// `createWithdrawRails`): the Lightning payout service is the one the
// network's bridge names.
// `timeout` is how long, in milliseconds, a lookup (`terms`, `address`) is
// waited for (`LIGHTNING_LOOKUP_MS`).
// `storage` (localStorage) keeps the intent of each payment whose outcome
// has not been heard (`pendingIntents`).
export function createLightning({ serialized, bound, attempt, requireWallet, viewOf, rails, storage = null, journal = (change) => change(storage), timeout = LIGHTNING_LOOKUP_MS }) {
  const pending = pendingIntents(journal);
  const answered = new Set();
  return {
    get available() { return rails.available; },
    // The routing fee cap the payout service the bridge names now quotes
    // for paying `sats` to `to` (`POST /fee-quote`), the service read
    // afresh from the bridge's status (`rails.lightning`), as a payment
    // reads it.
    async quote(to, sats, signal) {
      const endpoint = await rails.lightning(signal);
      const response = await fetch(endpoint.replace(/\/$/, "") + "/fee-quote", {
        method: "POST", headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ to, sats }), signal: AbortSignal.any([signal, AbortSignal.timeout(timeout)]), credentials: "omit", redirect: "error",
      });
      if (isRestarting(response)) throw restartingError();
      if (!response.ok) throw new Error(await quoteRefusal(response));
      const { fee_cap_sats: cap } = await response.json();
      if (!Number.isSafeInteger(cap) || cap < 0) throw new Error("Invalid routing fee quote");
      return cap;
    },
    // What the Lightning payout service pays (`{ network, min_sats, max_sats,
    // fee_limit_sats, retry_secs, courier, opens, closes, token_required? }`,
    // `opens` and `closes` its withdrawal window's first and last days, or
    // null), with `view`, the view a
    // payment is to be asked under. The terms are the network's, the same
    // for every wallet, and are asked outside the wallet's turn (as `list`
    // asks for statuses), within `timeout`, so a slow service holds up no
    // other wallet call in any tab. They are then given only in one short
    // turn of the wallet `view` names (`bound`), so a screen pinned to one
    // wallet never takes up another's: a wallet installed while they were
    // asked refuses them (`walletChanged`).
    terms: async (view) => {
      const expected = requireView(view);
      const terms = await lookup(() => requireWallet().lightning_terms(), timeout);
      return bound(expected, (wallet) => ({ ...terms, view: viewOf(wallet) }));
    },
    // A Lightning address's terms, through the Lightning payout service: `{ address,
    // min_msat, max_msat, metadata, description }`, the limits as the wallet
    // gives them (decimal strings; `lightningAddressLimits` reads them).
    // Throws, with a reason
    // to show, when it does not resolve. The same for every wallet of the
    // network, so it is asked outside the wallet's turn, within `timeout`.
    // The terms are those of the address asked for: an answer naming
    // another is refused, and the address kept is the one asked, so a payer
    // never approves, or pays, a payee they did not enter.
    address: async (name) => {
      const asked = lightningAddress(name) ?? String(name).trim().toLowerCase();
      const payee = await lookup(() => requireWallet().lightning_address(asked), timeout);
      if (String(payee?.address ?? "").toLowerCase() !== asked) {
        throw new Error("The Lightning payout service answered for another address");
      }
      return { ...payee, address: asked, description: lightningDescription(payee.metadata) };
    },
    // Parse a BOLT11 invoice (signature, `network` when given, two minutes
    // of lifetime left), independently of Glass requests.
    invoice: (text, network) => serialized(() => requireWallet().parse_lightning_invoice(String(text), network ?? undefined)),
    // Pay `sats` to `to`, a Lightning address or a canonical invoice, from
    // the wallet `view` names. For an address, `metadata` is its payment
    // details as shown and approved (`address`): the payment is refused,
    // spending nothing, if the address gives others now, and the service
    // pays only invoices made under them. It does not wait for an earlier
    // payment to land: one still landing refuses it as `pay` is refused. A
    // failure says what this attempt made (`paymentOutcome`: "made",
    // "not-made" or "unknown"), as a payment's does.
    // It is asked under the intent of an earlier attempt of the same terms
    // whose outcome was never heard, a reload or a closed tab ago even, so
    // that one is answered rather than paid again; else under a new one.
    // `token` is the withdrawal token where the service requires one.
    pay: async (view, to, sats, metadata, feeCap = 0, budget = sats, token = null) => {
      const key = await fingerprint([ownerOf(view), String(to).trim().replace(/^lightning:/i, "").toLowerCase(), String(budget)]);
      const details = await fingerprint(feeCap ? [metadata ?? null, feeCap] : metadata ?? null);
      // The intent this attempt is asked under, once it is taken; null
      // while nothing was asked.
      let taken = null;
      let payment;
      try {
        payment = await attempt(view, async (wallet) => {
          // Nothing is spent before `pay_lightning` is asked: a failure
          // until then (the journal's write, the read of earlier payments)
          // made nothing.
          let intent;
          let before;
          try {
            intent = pending.take(key, details, answered);
            if (intent.resuming) {
              const previous = (await wallet.lightning_payments(false)).find((p) => p.intent === intent.intent && p.payment != null);
              if (previous) {
                taken = intent.intent;
                return { ...previous, recovered: true };
              }
              if (intent.details !== details) {
                throw Object.assign(new Error("The address details changed while an earlier payment was unresolved. Check Activity before starting another payment."), {
                  earlierIntent: intent.intent,
                });
              }
            }
            before = sentIds(wallet);
          } catch (error) {
            throw lightningFailure(error, "not-made");
          }
          taken = intent.intent;
          try {
            return await wallet.pay_lightning(String(to), BigInt(sats), metadata ?? undefined, intent.intent, 0, BigInt(feeCap), ...(token ? [token] : []));
          } catch (error) {
            const outcome = paymentOutcome(error, before, sentIds(wallet));
            // An attempt whose outcome is unknown keeps its intent, for a
            // retry to be answered under it.
            if (outcome === "unknown") taken = null;
            throw lightningFailure(error, outcome);
          }
        });
      } catch (error) {
        // An attempt the turn's end left unknown keeps its intent too.
        if (error?.paymentOutcome === "unknown") taken = null;
        retire(view, taken);
        throw error;
      }
      retire(view, taken);
      return payment;
    },
    // Forget the earlier attempt `intent`, which made no payment, so that
    // a payment of its terms is asked under a new intent.
    forgetAttempt: (view, intent) => bound(view, async (wallet) => {
      await wallet.cancel_unpaid_lightning(intent);
      pending.settle(intent);
    }),
    // Drop the payments recorded and never made, as a page closed in between
    // leaves one, so that their withdrawal tokens are usable again: the
    // wallet counts a token as used from the record on. The wallet refuses
    // to drop one it did make, and the turn is no other tab's payment's.
    // A retry of its terms makes it afresh, under the same intent.
    releaseUnpaid: (view) => bound(view, async (wallet) => {
      for (const p of await wallet.lightning_payments(false)) {
        if (p.state === "recorded" && p.payment == null && p.intent) await wallet.cancel_unpaid_lightning(p.intent).catch(() => {});
      }
    }),
    // The Lightning payments of the wallet `view` names, oldest first; with
    // `refresh` the service is asked about the open ones first. The asking
    // is done outside the wallet's turn, so a slow service holds up no other
    // wallet call in any tab, and only of a wallet of the identity `view`
    // names; what it said is then kept in one short turn, bound to the view
    // it was asked for. A failed ask leaves what is known.
    list: async (view, refresh = false) => {
      if (refresh) {
        let statuses = null;
        try {
          const wallet = requireWallet();
          if (wallet.identity() === ownerOf(view)) statuses = await wallet.lightning_statuses();
        } catch {}
        if (statuses) {
          try {
            return await bound(view, (wallet) => wallet.apply_lightning_statuses(statuses));
          } catch (error) {
            if (error?.walletChanged || error instanceof TypeError) throw error;
          }
        }
      }
      return bound(view, (wallet) => wallet.lightning_payments(false));
    },
  };

  // The caller receives a payment's result in the current microtask turn.
  // Its durable intent is retired in a later task, so closing the tab
  // before delivery leaves enough to recover the debit.
  function retire(view, intent) {
    if (!intent) return;
    answered.add(intent);
    setTimeout(() => {
      bound(view, () => pending.settle(intent)).then(
        () => answered.delete(intent),
        () => {}, // Keep the durable entry available after a storage failure.
      );
    }, 0);
  }
}

// Only digests and opaque intents are stored. The production journal runs
// under the wallet lock and belongs to the current wallet's metadata.
const PENDING_KEY = "glass_lightning_pending";

async function fingerprint(value) {
  const bytes = new TextEncoder().encode(JSON.stringify(value));
  const digest = await crypto.subtle.digest("SHA-256", bytes);
  return Array.from(new Uint8Array(digest), (byte) => byte.toString(16).padStart(2, "0")).join("");
}

function pendingIntents(journal) {
  let memory = [];
  const update = (change) => journal((storage) => {
    const raw = storage?.getItem(PENDING_KEY);
    const list = storage ? JSON.parse(raw ?? "[]") : memory;
    const result = change(list);
    if (storage) {
      if (list.length) storage.setItem(PENDING_KEY, JSON.stringify(list));
      else storage.removeItem(PENDING_KEY);
    } else {
      memory = list;
    }
    return result;
  });
  return {
    take(key, details, answered) {
      return update((list) => {
        const index = list.findIndex((p) => p.key === key);
        if (index >= 0) {
          const previous = list[index];
          if (!answered.has(previous.intent)) return { ...previous, resuming: true };
          list.splice(index, 1);
          answered.delete(previous.intent);
        }
        const attempt = { key, details, intent: `lightning-${randomHex(16)}` };
        list.push(attempt);
        return attempt;
      });
    },
    settle(intent) {
      update((list) => {
        const index = list.findIndex((p) => p.intent === intent);
        if (index >= 0) list.splice(index, 1);
      });
    },
  };
}

function randomHex(bytes) {
  return Array.from(crypto.getRandomValues(new Uint8Array(bytes)), (b) => b.toString(16).padStart(2, "0")).join("");
}

function sentIds(wallet) {
  try {
    return new Set(wallet.history().filter((t) => t.direction === "sent").map((t) => String(t.id)));
  } catch {
    return null;
  }
}

// What the failed attempt made. The wallet's own word (`paymentOutcome`)
// stands where it gives one. Otherwise: the wallet names the coins a
// payment left behind (`paymentIds`); it cannot be told when the wallet asks
// for a review (`reviewPayment`: an earlier payment was interrupted, or
// storage could not confirm this one); else a sent payment new to the
// history, read in the same turn, says it was made, and an unchanged
// history says it was not.
function paymentOutcome(error, before, after) {
  if (["made", "not-made", "unknown"].includes(error?.paymentOutcome)) return error.paymentOutcome;
  if (Array.isArray(error?.paymentIds) && error.paymentIds.length) return "made";
  if (error?.reviewPayment) return "unknown";
  if (!before || !after) return "unknown";
  if ([...after].some((id) => !before.has(id))) return "made";
  return before.size === after.size ? "not-made" : "unknown";
}

// The binding's error is left untouched (it may be frozen); the failure
// carries its fields and the outcome.
function lightningFailure(error, outcome) {
  const failure = new Error(error?.message ?? String(error), { cause: error });
  if (error !== null && typeof error === "object") {
    for (const key of Object.keys(error)) {
      if (key !== "paymentOutcome") failure[key] = error[key];
    }
  }
  failure.paymentOutcome = outcome;
  return failure;
}

// The `text/plain` description in a Lightning address's LNURL-pay metadata
// (LUD-06), or "".
export function lightningDescription(metadata) {
  try {
    return String(JSON.parse(metadata).find((entry) => entry?.[0] === "text/plain")?.[1] ?? "");
  } catch {
    return "";
  }
}

// This only chooses the parser; the wallet validates the signed invoice.
export const isLightningInvoice = (text) => /^(?:lightning:)?ln(?:bc|tb)/i.test(String(text).trim());

// Lightning addresses (LUD-16): `name@domain`, or `lightning:name@domain`.
const LIGHTNING_ADDRESS = /^(?:lightning:)?([a-z0-9\-_.+]+)@((?:[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.)+[a-z]{2,63})$/i;

// The address `text` names, lower-cased, or null.
export function lightningAddress(text) {
  const match = LIGHTNING_ADDRESS.exec(String(text ?? "").trim());
  return match ? `${match[1]}@${match[2]}`.toLowerCase() : null;
}

// Millisatoshis (a number, or the decimal string the wallet gives, exact
// beyond what a number holds) as whole sats, rounded `up` or down. Sats
// above Number.MAX_SAFE_INTEGER, more than there are, read as that: every
// use sets them against the payout service's own, far smaller, bounds.
function wholeSats(msat, up) {
  const sats = (BigInt(msat) + (up ? 999n : 0n)) / 1000n;
  return sats > BigInt(Number.MAX_SAFE_INTEGER) ? Number.MAX_SAFE_INTEGER : Number(sats);
}

// The whole sats `payee` (as `address` gives) takes: `{ min, max }`,
// `min > max` when it takes none.
export const lightningAddressLimits = (payee) => ({ min: wholeSats(payee.min_msat, true), max: wholeSats(payee.max_msat, false) });

// Why `sats` cannot be sent to `payee`, or "".
export function lightningAddressRefusal(payee, sats, format = String) {
  if (!payee?.address) return "";
  const { min, max } = lightningAddressLimits(payee);
  if (min > max) return `${payee.address} takes no whole-sat amount`;
  if (sats < min) return `${payee.address} takes at least ${format(min)}`;
  if (sats > max) return `${payee.address} takes at most ${format(max)}`;
  return "";
}

// Why the payout service gave no routing fee quote: its own reason when it
// refuses the amount or the payee (422, plain text, one short line), else
// that none is available.
async function quoteRefusal(response) {
  if (response.status === 422) {
    const reason = (await response.text().catch(() => "")).trim();
    if (reason && reason.length <= 200 && !/[\r\n<]/.test(reason)) return reason;
  }
  return "No routing fee quote available";
}

// Why `sats` cannot be paid over Lightning under the Lightning payout service's
// `terms`, or by `payee` (a Lightning address's terms, if one), or "".
export function lightningRefusal(terms, payee, sats, format = String) {
  if (terms) {
    if (sats < terms.min_sats) return `Pay at least ${format(terms.min_sats)} over Lightning`;
    if (terms.max_sats != null && sats > terms.max_sats) return `Pay at most ${format(terms.max_sats)} over Lightning at a time`;
  }
  return lightningAddressRefusal(payee, sats, format);
}

// Why `sats`, a total the routing fee cap comes out of (an amountless
// invoice's, an address's), is too small to pay over Lightning under the
// payout service's `terms` and `payee`'s (a Lightning address's terms, if
// one), or "": the recipient's share must meet the minimum after the cap,
// so a total under it is refused without asking for a quote. One at the
// minimum is quoted, since the cap can be nothing.
export function lightningTotalRefusal(terms, payee, sats, format = String) {
  const floor = payee?.address ? lightningAddressRange(terms, payee).min : terms?.min_sats ?? 0;
  if (sats >= floor) return "";
  const refusal = lightningRefusal(terms, payee, sats, format);
  return / at least /.test(refusal) ? `${refusal}, plus the routing fee` : refusal;
}

// The amounts a payment to `payee` can be under the Lightning payout service's `terms`
// too: `{ min, max }`.
export function lightningAddressRange(terms, payee) {
  const { min, max } = lightningAddressLimits(payee);
  const ceiling = terms?.max_sats;
  return { min: Math.max(min, terms?.min_sats ?? 0), max: ceiling == null ? max : Math.min(max, ceiling) };
}

// Whether a Lightning payment in `state` still has something to hear from
// the Lightning payout service: a lost coin may land after all, and a kept
// one may be settled by the service's operator.
export const openLightning = (state) => ["recorded", "sending", "refunding", "lost", "kept"].includes(state);

// How often the Lightning payout service is asked about open Lightning payments.
export const LIGHTNING_CHECK_MS = 15 * 1000;

// A Lightning payment's line in Activity, by where it stands.
export function lightningLabel(payment) {
  switch (payment.state) {
    case "paid": return "Paid over Lightning";
    case "refunding": return "Lightning failed";
    case "refunded": return "Lightning failed · coins returned";
    // The coin never landed: nothing was paid, and nothing is coming back.
    case "lost": return "Lightning not paid";
    // The service holds the coin and cannot return it.
    case "kept": return "Lightning not paid · coins held";
    default: return "Paying over Lightning";
  }
}

export function lightningMemo(payment) {
  switch (payment.state) {
    case "paid": return payment.kind === "address" ? `to ${payment.to}` : "";
    case "refunding": return "Your coins are coming back";
    case "refunded": return "";
    case "lost": return "It did not reach the service; nothing was paid";
    case "kept": return `The service holds your coins and could not return them${payment.reason ? `: ${payment.reason}` : ""}`;
    default: return payment.reason ? `Retrying: ${payment.reason}` : payment.kind === "address" ? `to ${payment.to}` : "";
  }
}
