# The browser wallet in a worker

`web/client/src/wallet-proxy.js` (the page), `wallet-worker.js` (the
worker's side, `serve`) and `wallet-worker-main.js` (the worker's entry,
built by `web/build.mjs`).

## 1. Why

The browser wallet's module (`glass-wallet-wasm`) runs on the page's thread.
Under MORPS every account transition proves there, at one thread: about
0.7 to 1.2 s a proof in Chromium on an M1 Max, four proofs to a send. The
page cannot draw or take input meanwhile. A proof cannot be handed alone
to a worker: every proof is made inside a synchronous `glass_wallet::Wallet`
method (`advance`, `generate_with`, `prepare_sigil`, `coin_proof`), reached
from 13 or more async `WalletService` sites. The page's thread may not
block on a worker, and a call cannot be re-run after its proof arrives: its
seeds are drawn afresh and one call can make several proofs. So the
wallet itself moves to a worker. Rust does not change.

## 2. The split

| Runs | Where | Why |
|---|---|---|
| The `GlassWallet` instance and every call on it | the worker | they prove, decide and hash |
| Static calls that open, create, restore or prove (`create`, `open`, `restore`, `restored_keyfile`, `give`, `gift_status`, `sweep_gift`, `prepare_gift_sweep`, `withdraw`, `pay_lightning`, the other `async` statics) | the worker | the same |
| Static calls that only parse or read (`parse_request`, `gift_address`, `gift_secret`, `keyfile_identity`, `keyfile_addresses`, `keyfile_owner`, `network_id`, `max_handoff_file_bytes`, `usable_*`, `parse_lightning_invoice`, `exists`, `stored_mnemonic`, `stored_on_other_network`, `previous_network_keyfile`, `checked_keyfile`) | a second instance of the same module on the page | they are synchronous where the page calls them, and cheap |
| The Web Locks, the `storage` listener, `localStorage` itself | the page | a worker has no `localStorage`; the locks stay where they are taken now |

The page's instance never proves. It does decide: `keyfile_identity`,
`keyfile_owner`, `keyfile_addresses` and `checked_keyfile` open a keyfile
through `Wallet::build`, which decides its account proof
(`crates/wallet/src/wallet.rs`, `build`), and under `Mock` a MORPS keyfile
reads as none. So the page's instance holds the MORPS verifier as it does
now (a new static, `GlassWallet.load_prover(network)`, builds it without
opening a wallet), and these reads cost what they cost now, about 57 ms
each in Chromium. Moving them too is a later step. The module is fetched
once and compiled twice.

## 3. Calls

`web/client/src/wallet-worker.js` loads the module, takes the MORPS key
directory (transferred, not copied), and answers `{id, target, method,
args}` with `{id, ok, value}` or `{id, ok: false, error}`, the error's
`message` and `name` kept so the page's classification of errors does not
change. One exception: a call whose failure the module marks as caused
by a service's `503` (`serviceUnavailable: true`), and during which the
public site gave its restart answer (`503` with `X-Maintenance: restart`,
[web app: Restarts](../web/README.md#restarts)), fails with
`restarting: true` and the app's "back in a minute" message in place of
the module's, which the module cannot tell from any other `503`; every
other property, `paymentOutcome`, `serviceUnavailable` and the error codes
included, is kept. The worker counts those answers through the global's
`fetch`, a count its calls share, so it cannot tell which `503` a call
failed on: a failure without the mark keeps the module's message whatever
else met a restart answer meanwhile. The module's own handling of the
request, its retries and pending state included, is unchanged.

`target` is a static name or an instance handle: the worker keeps its
instances in a table, and an `instance` result is returned as its handle.
So is one a result carries as a member: `create` answers `{ wallet,
address, mnemonic }`, and its `wallet` crosses as a handle (`members`)
that the page adopts, since a posted copy of it would have no methods.

`web/client/src/wallet-proxy.js` is the page's `GlassWallet`: the same
names, each a call to the worker. The instance's 47 synchronous methods
stay synchronous where the page reads them synchronously (`viewOf`, the
metadata's `requestStatus` and others are synchronous functions):

- The 24 that take no argument (`identity`, `instance`, `balance`,
  `history`, `requests`, `holds_receipt`, `ratchet_pending`, …) answer
  from a snapshot the worker posts after every call, taken once the call
  has settled, so it is the wallet as the call left it. A getter that threw
  in the worker throws the same error on the page, unless it answered
  before: a getter can throw while another call holds the wallet, and the
  page keeps its last answer then.
- `request_status` answers from the snapshot for each of the wallet's
  requests; another request is asked of the worker.
- The rest (`payee`, `attribution`, `contact_card`, `tip_batch_ids`,
  `with_courier`, `is_l1_address`, …, and `mnemonic` and
  `export_keyfile`, which are not copied into snapshots) return promises;
  their about ten synchronous call sites gain an `await`.
- `set_courier` and `set_collect_couriers` are posted and not awaited:
  messages keep their order, so the next call sees them.

`subscribe(listener)`: the worker subscribes once a wallet and posts each
event; the proxy calls the listeners. Events arrive after the call that
caused them has posted its storage writes (§4), never during it, so the
module's warning against calling back during an event no longer applies.

`set_clock`: the page's clock cannot be called from the worker; the worker
uses its own `Date.now()`, the same clock.

`pagehide` and `pageshow` are forwarded to the worker, which the module
already listens for on its global; a call parked by a page being left
reloads the page from the page's side.

A browser without module workers runs the worker's code on the page
through the same proxy: one code path, two transports. The node tests of
the app's JavaScript use the in-page transport; `*-wasm.test.mjs` import
the module directly and do not change.

## 4. Storage

The worker's module stores through `GlassWallet.use_storage(store)`, which
it already takes: `store` is a `Map` filled from the page's `localStorage`
when the worker starts. Every `set_item` and `remove_item` changes the map
and posts `{write: [key, value]}`. Messages keep their order, so the page
writes `localStorage` before it resolves the call that made the write: a
call reported done is saved, as now.

What changes: a write is in `localStorage` a message later than the module
made it, not in the same tick. So no request leaves the worker before the
writes made before it are saved: the worker's `fetch` (the module calls the
global's) first waits for the page's acknowledgement of every write posted
so far. A signed publication is in `localStorage` before it is published,
as now. A tab closed between a write and the end of its call loses what the
call saved after its last request, as it would lose an unfinished call
now; the call was not yet reported done.

Writes from elsewhere reach the worker's map: another tab's (the page's
`storage` event, forwarded), and the page's own instance's (`clear_keyfile`,
`import_keyfile` move to the worker, so the page's instance writes nothing).

## 5. What it costs and what it does not fix

- Each call is a message, and each answer carries every open wallet's
  snapshot: microseconds to a few milliseconds, against the work it waits
  on. A getter without arguments is no message.
- The proving memory is the worker's; the page's instance holds the
  verifier for its keyfile reads, as now.
- Content Security Policy: the worker is a same-origin module file built by
  `web/build.mjs` (as `qr-worker.js` is), so `worker-src 'self'` suffices.
- Not threads: proving stays single-threaded, only off the page. A threaded
  module is a separate step (nightly, `+atomics`, cross-origin isolation).

## 6. Checks

- `web/client/src/wallet-worker.test.mjs` drives `serve` over a
  `MessageChannel` with a stand-in module: snapshots, writes before
  requests, a refused write, an error's outcome.
- The client-wallet tests run against a stand-in for the proxy, as they
  did for the module: they do not cover the proxy itself.
- In the app, against a local MORPS node: a create, a coin received, a
  reload, a send, with no main-thread task over 50 ms while proving.
