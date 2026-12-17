# Contributing

Start with the [project map](AGENTS.md), then read the guide for the component you
are changing. [Status](docs/status.md) distinguishes executable checks from the
missing proof system; preserve that distinction in code, tests, and explanations.

## Environment

- The Rust toolchain is pinned in [rust-toolchain.toml](rust-toolchain.toml),
  with `rustfmt`, `clippy` and the wasm32 target. With rustup, the first `cargo`
  command in the repository installs it; CI and the Nix shell read the same file.
  It is separate from the minimum supported Rust, 1.89 (`rust-version` in
  [Cargo.toml](Cargo.toml)): Clippy's `incompatible_msrv` lint flags
  standard-library APIs newer than that outside test code, but no CI job builds
  with 1.89 itself.
- A newer Rust is a change to `channel` in rust-toolchain.toml; nothing else
  names the version. Dependabot opens that PR for each stable release, and
  [Rust toolchain bumps](#rust-toolchain-bumps) says how to land it.
- Native tests use in-memory DA and local HTTP servers. They need loopback sockets
  and temporary storage, but no Bitcoin node, funded key, or external service.
- The first Cargo run needs registry access unless dependencies are cached.
- Deployment regressions (`python3 -m unittest discover -s deploy/tests`) need
  Python 3, Node.js 22 and loopback sockets; they need no npm install or
  external service. CI provisions Node before running this suite.

```sh
cargo build --locked
cargo fmt --all -- --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```

These match the [CI checks](.github/workflows/ci.yml). A sandbox that prohibits
loopback can fail integration tests before exercising the code; report that
restriction and the failing command rather than claiming a pass.

## Pick checks that exercise the change

Run the smallest relevant test while iterating, then the Rust checks above for
Rust changes. For documentation-only changes, review the edited text and links.
`docs/` is an mdBook whose chapters are listed in [docs/SUMMARY.md](docs/SUMMARY.md).
It currently contains only the protocol specification; the implementation
guides stay as Markdown in the repository. Run `mdbook build docs`
(output in `target/book`) to check rendering. Math needs the preprocessor:
`cargo install mdbook-katex`. It renders only math inside `$...$` or `$$...$$`
(wrap LaTeX environments such as `align*` in `$$`), and a "Rendering failed"
warning means a formula was published as raw LaTeX; the workflow fails on both.
The sigils figure is TikZ in a `$$...$$` block, rendered to inline SVG by `mdbook-tikz`
(`cargo install mdbook-tikz`), which needs `pdflatex` and `pdf2svg` on `PATH`
(`brew install pdf2svg` on macOS; the workflow lists the Ubuntu packages). A
figure that fails to compile shows its error on the page, and the workflow
fails. The ledger figure is a PNG in `docs/spec/`.
Pushes to `main` that touch `docs/` publish the
book to a public GitHub Pages site, https://spec.shieldedcsv.com/
([workflow](.github/workflows/book.yml)).
Anything added to `SUMMARY.md` or linked from a page in it becomes public.
A pull request that changes `docs/spec.md` must also update the revision date
in its header; the workflow fails otherwise.

| Change | Focused starting command | What to inspect |
| --- | --- | --- |
| Hash / canonical encoding | `cargo test --locked -p glass-core hash::tests` | MORPS vectors, framing, domain separation; also test the changed serializer |
| Consensus / persistence | `cargo test --locked -p glass-core ledger::` | Window expiry, empty blocks, identical node roots, malformed proofs, reopen/crash cases |
| Relation / witness | `cargo test --locked -p glass-core relations::` | Valid chain and a rejected violating witness |
| Account state / keys | `cargo test --locked -p glass-wallet` | Frozen pending state, keyfile reconstruction, replay and recipient checks |
| Shared payment flow | `cargo test --locked -p glass-cli --test wallet_service` | Persistence before submit, retry and stale re-sign, `pay`'s up-front checks, delivery failure, service events |
| CLI handoff | `cargo test --locked -p glass-cli --test cli_flow --test cli_receive` | Full payment, `pay`'s `--to` groups, and bare-code rejection through the binary |
| Validator sequencing | `cargo test --locked -p glass-cli --test validator_sequencing` | Two wallets paying before anything is posted, a validator restart with unposted blocks, a scanning node rebuilt from batches, a lost batch posted again, payments linked to their transaction once it lands |
| Faucet | `cargo test --locked -p glass-cli --lib --test faucet faucet` and `cargo test --locked -p glass-wallet --lib faucet_tokens` | A campaign's claim tokens per login and one wallet (a first token good any day and paid more, a day's token spent once and only that day), a late sign-in getting the days left, a restored wallet finding its sign-in, enrolment places by the day and the cap, an account made after the cutoff turned away, the welcome budget, the secret and records deleted when the campaign is over, a repeating campaign's windows (new keys and enrolments each window, a late request leaving the next window open, the welcome budget released again, a start finding another window's files or a changed `campaign_days`), records across a restart, login state and cookie, payout through the courier, an empty faucet; the wallet's seed-derived token requests and its check of the faucet's responses |
| Withdrawals / bridge | `cargo test --locked -p glass-core claim::withdrawal -p glass-node bridge` and `cargo test --locked -p glass-cli --test wallet_service withdrawal --test cli_flow withdrawal` | Commitment domain, the bridge key kept with each withdrawal, a status missing a way to withdraw refused, policy refusals, a claim acknowledged then paid at depth, a dead sigil expiring, the bridge reopened from its log, the wallet's keyfile keeping the opening and outcome |
| Publisher / HTTP / DA | `cargo test --locked -p glass-node` | Submit error classes, publisher identity, scanning and config |
| Service latency, node memory | `load/profile.sh vrpc -e MODE=ramp` ([load/README.md](load/README.md)) | p95 per VU level against the thresholds, RSS and fds per run; needs k6 |
| Flood resistance, concurrent users | `load/profile.sh flood <scenario>` ([load/README.md](load/README.md#floods)) | a legitimate wallet's latency and failures during each attack (exit 1 when it degrades); payments per user level; no k6 |

Reuse [core fixtures](crates/core/src/testing.rs) and
[node fixtures](crates/node/src/testing.rs) through their `testing` features.
Regression tests should fail for the broken behavior. Formatters and Clippy own
mechanical style; comments explain the code and constraints that are not visible
from it. Avoid duplicating payment logic in the CLI or WASM wrapper.

For a consensus benchmark, run
`cargo run --locked --release -p glass-core --example snapshot_bench` and record
hardware, parameters, and revision. Existing timing anecdotes are not a baseline
for a different machine.

## Browser target

Native tests do not compile the WASM binding's target-specific code. Changes to
core, wallet portability, or the binding should also build the browser package:

```sh
scripts/build-wasm.sh
```

[The build script](scripts/build-wasm.sh) documents the required WASM-capable C
compiler and libc headers, and installs the `wasm-bindgen-cli` version matching
[the binding crate](crates/wallet-wasm/Cargo.toml) when the one on `PATH` differs.
With Nix it runs inside the repository's [flake](flake.nix), whose `nix develop`
shell has everything this guide uses: the pinned Rust with the wasm32 target, the
wasm C compiler and headers, `wasm-bindgen-cli`, binaryen, Node.js 22 and Python.
Outside Nix, rustup adds the wasm32 target with the pinned toolchain; set the
documented compiler/header variables.
`scripts/build-wasm.sh web/client/pkg` builds the package the [web app](web/README.md)
loads; CI builds it and the app bundle on every pull request. Report a
missing toolchain as an unrun check. A build alone is not a browser runtime test.
A change to [`sdk/`](sdk/README.md), or to a binding it calls, also runs the
SDK's build and tests against that package: `npm run build && npm test` in
`sdk/`, as CI's `web` job does.

## Rust toolchain bumps

After each stable Rust release, [Dependabot](.github/dependabot.yml) opens a PR
that changes `channel` in rust-toolchain.toml, and the
[Rust toolchain lock](.github/workflows/rust-toolchain-lock.yml) workflow pushes
the matching rust-overlay update in `flake.lock` to it, which the Nix shell and
so CI's wasm build need. Landing it takes someone with write access. Until it is
merged nothing else changes: `main`, other PRs and deploys keep the current pin,
so a stuck bump is not urgent.

Every bump:

1. If the PR's merge box shows **Awaiting approval**, select it, then **Approve
   workflows to run**. GitHub holds CI for a commit the lock workflow pushed.
   When `flake.lock` needed no change the workflow pushes nothing, so there is
   no prompt and CI has already run on Dependabot's commit.
2. Let the lock workflow finish before pushing to the branch: it pushes only
   onto the commit it started from. Then, if `check` fails on new lints or
   formatting, fix them on the same branch. Keep the 1.89 minimum: a
   suggested replacement can be newer, such as `try_update` in place of
   `fetch_update`. Clippy's `incompatible_msrv` catches that outside tests
   only, so check fixes with `cargo +1.89.0 check --all-targets --locked`.
3. When CI passes, merge by hand. Merging deploys nothing: `Deploy` and
   `Deploy staging` run only when dispatched.

Once anyone else has pushed to the branch, Dependabot stops rebasing it; if
`main` moves on, rebase it yourself (`@dependabot recreate` would drop those
commits).

If the lock workflow fails, read its log:

- `error: Stable 1.x.y is not available`: rust-overlay has not caught up with
  the release. If nobody has pushed to the branch since, re-run the
  failed jobs from the run's page a day later. A re-run starts from the same
  commit as the first run, so once the branch has moved, update the lock by
  hand instead.
- The push was rejected as `stale info`: the branch moved while the workflow
  ran. Update the lock by hand.
- A download failed (for example `unable to download` or an HTTP error while
  fetching an input): re-run the failed jobs; nothing needs changing.
- An evaluation error inside rust-overlay's code, such as an attribute or
  function it expects from nixpkgs that is missing: the new rust-overlay needs a
  newer nixpkgs than `flake.lock` has. Refresh nixpkgs.
- Anything else: diagnose it from the log before changing nixpkgs, since a
  refresh changes the compilers that build the wallet.

### Updating the Nix lock by hand

This and the nixpkgs refresh below need Nix (Linux or macOS) with its
`nix-command` and `flakes` features. Some installers turn them on; otherwise add
`experimental-features = nix-command flakes` to `~/.config/nix/nix.conf`, or
pass `--extra-experimental-features 'nix-command flakes'` to each `nix` command,
as scripts/build-wasm.sh does. Work from the repository root on the PR's branch
at its current tip (`gh pr checkout <number>`, or `git pull` on the branch):

```sh
# Each step runs only if the one before it succeeded.
nix flake update rust-overlay &&
  nix develop --command true &&
  git commit -m 'Update rust-overlay for the new Rust pin' flake.lock &&
  git push
```

`nix develop --command true` checks that the shell still evaluates with the new
pin; if it fails, nothing is committed.

CI runs on your own push without the approval step.

### Refreshing nixpkgs

nixpkgs supplies the C compiler, wasi-libc headers, `wasm-bindgen-cli` and
binaryen that build the browser wallet, so a refresh changes the wallet code
users run once it deploys; test it as a compiler upgrade. Do it on the bump PR's
branch when the lock workflow needs it, or in a PR of its own at any time to
keep the gap small. It needs the Nix setup above.

1. `nix flake update nixpkgs rust-overlay`.
2. `nix develop --command true` checks that the shell still evaluates. If
   `wasm-bindgen-cli_0_2_127` is missing, nixpkgs has dropped that copy: name
   the one matching the `wasm-bindgen` version in Cargo.lock
   (`cargo pkgid -p wasm-bindgen`) in [flake.nix](flake.nix), or upgrade
   `wasm-bindgen` in its own PR first. Other errors name the attribute that
   moved.
3. Delete `web/node_modules` if an `npm ci` made it, enter the shell with
   `nix develop`, and run the build and tests of CI's `web` job
   ([ci.yml](.github/workflows/ci.yml)) in it. The shell links
   `web/node_modules` to the npm packages Nix built from
   `web/package-lock.json`, so there is no `npm ci`; over an existing install
   it prints `cowardly refusing to link` and keeps the old packages.

   ```sh
   scripts/build-wasm.sh web/client/pkg
   cd web
   node --test tests/*.test.js client/src/*.test.mjs client/src/transfer-progress.test.js
   npm run build
   ```

   If ci.yml's commands have changed, use those. If the C dependencies stop
   compiling on a wasi-libc header error, newer headers may require
   `-D__wasi__=1` in flake.nix's `CFLAGS_wasm32_unknown_unknown`.
4. Run the wallet locally ([web app: Run](web/README.md#run)) and make a
   payment in a browser. A passing build does not show that the new compilers
   produce a working wallet.
5. Commit `flake.lock` and any flake.nix change to the branch and push.

## Changes and handoffs

1. State the intended behavior and acceptance check. Trace callers across the
   relevant crate boundaries before editing a shared function.
2. Keep the change scoped. For a multi-session task, put a short plan in the PR
   description or a task document linked there: scope, decisions, current evidence,
   remaining work. Update it at handoff, including the commit and exact commands.
3. Update the owning guide when an invariant, flow, or limitation changes. Add a
   regression test for a behavior change; update format vectors deliberately.
4. In the PR, explain the problem, resulting behavior, checks run, and remaining
   limitations. For protocol changes, include the local spec section, affected
   encodings/versions and compatibility impact. Any change to a hash preimage,
   wire or persistence format, ingest rule or relation bumps `CONSENSUS_VERSION`
   in `crates/core/src/parameters.rs`. Keep private discussion out.

### The nonce rule

A change the main demo's node or faucet cannot resume its data under needs a
new network on the demo. A `CONSENSUS_VERSION` bump is one by itself: the
version is part of the [network identity](docs/consensus.md#network-identity),
which the deploy compares with the network the host runs. Any other such
change needs a new `nonce` in
[`deploy/glass_coins.toml`](deploy/glass_coins.toml) in the same pull request
(`openssl rand -hex 32`): a new ledger sidecar or publisher log format without
a consensus bump, a new `KEYFILE_FORMAT` that does not read the format before
it (the faucet's wallet is a keyfile; one that does, as
[keeping testers' wallets](#keeping-testers-wallets) requires, needs no new
nonce), and any change to `[genesis_deposit]`. None of these is in the
identity.

A new identity is a new network: wallets of the network before are refused as
another network's and offered to save themselves or start anew, and their
coins are gone with its ledger. Dispatch `Deploy` from `main` with
`reset_network=true` to start a new network. The host only accepts an
identity it has never run: it keeps the identities of the networks
before, and refuses one of them, so reverting to an earlier revision does not
deploy. Under the identity it runs it changes nothing it cannot resume: if
the faucet's wallet is no longer the one the genesis deposit pays, or the node
refuses its data (a lost ledger among them), the deploy fails and keeps
the data in place. If the previous node was healthy, the installer attempts
to restore it with the previous binary, config and unit. It also restarts
a previously active faucet once its wallet is verified
([`deploy/install-node.sh`](deploy/install-node.sh)). The node itself refuses
to start a ledger from nothing without the start permit the deploy writes
only for a new network (`ledger_start_permit`), and consumes that permit once
the ledger's first checkpoint is durable, so a lost ledger is refused after a
reboot or a crash too. The rule exists because the genesis deposit and block
1's place on the DA chain are outside the identity: a ledger rebuilt under
the same identity would pass every wallet's network check while holding none
of its coins.

While the network has no users, a new network is the whole cost of such a
change. Once it has users the network must not change, so such a change then
needs a migration and cannot be deployed as a new network. Staging checks
upgrades against its independent network identity and requires an explicit
`Deploy staging` dispatch with `reset_staging_network=true` to replace it
under a fresh DA marker.

The [Bitcoin mainnet runbook](deploy/mainnet/README.md) covers the separate
host, network, approval and manual workflow. Demo and staging resets apply
only to Mutinynet.

Use memory DA for development (the default in
[the example config](config/glass_coins.example.toml)).
[Mutinynet config](config/mutinynet.toml) and [deployment](.github/workflows/deploy.yml)
perform real external operations; running tests does not authorize either.
`da = "bitcoin"` publishes on Bitcoin mainnet and pays its fees in real bitcoin from the
DA funding key; no test runs it, and only a task that authorizes mainnet publication
may.
`da = "regtest"` runs against a local `bitcoind -regtest` instead (`[bitcoind]`
in the config). The node is pinned to Bitcoin Core 31.3, a final release from
bitcoincore.org and the one its bitcoind tests run against, and refuses a
`bitcoind` of any other release when it connects (`PINNED_CORE_VERSION` in
`crates/node/src/da/network.rs`). Bitcoin Core 32 is not supported yet: it no
longer returns `bip125-replaceable` from `gettransaction` and
`getmempoolentry`, which the node's RPC client requires. One ignored test
starts its own `bitcoind` (it must be on the `PATH`) and takes a withdrawal
through to a mined payout transaction; five more publish through a regtest
node started as the first one's doc comment says
(`regtest_rpc_round_trip` in `crates/node/src/da/annex.rs`):

```sh
cargo test -p glass-cli --test regtest_withdrawal -- --ignored --nocapture
cargo test -p glass-node regtest_ -- --ignored --test-threads 1
```

Moving the pin changes that constant and `core_version` in
[`deploy/install-mainnet-node.sh`](deploy/install-mainnet-node.sh), which
refuses a host on another release before it installs, together, after both
commands pass against the new release.

### Keeping testers' wallets

**Status: not in force.** This rule comes into force at the last step of
[Opening staging to testers](web/README.md#opening-staging-to-testers),
which replaces this line. Until then the rest of this section describes
what will apply.

Once external testers use the staging wallet, a change reaches them in
place: staging upgrades on its own network with every deploy, and only an
explicit reset starts a new one ([web app: Deploy](web/README.md#deploy)).
What a change can still cost a tester is data the new build refuses to
read. A change must not do that.

**Keyfiles and backups.** `Wallet::from_keyfile` and `Wallet::from_backup`
(`crates/wallet/src/wallet.rs`) refuse every format but `KEYFILE_FORMAT`.
After a bump the browser says the wallet was saved by an older version and
cannot be opened, and the 12 words do not help: they restore through the
courier backup, which is refused as older too (`WalletError::OlderBackup`).
So a change to the keyfile or backup format keeps reading every format
staging has run since its last reset, and upgrades it on open; the wallet
writes the current format at its next save. The reader goes into the shared
decoding (`Wallet::decode_keyfile`, and the `Backup` decoding behind
`Wallet::from_backup` and `Wallet::escrow_account`), not into one service's
open, since every wallet on staging is a keyfile: the testers' browser
wallets and their backups, the faucet's and the Lightning payout service's
wallets, and the names service's escrow accounts. The staging upgrade opens
the faucet's and the payout service's wallets with the candidate binary
before installing it (`deploy/staging/upgrade.sh`), so a missing reader
fails the deploy there; nothing checks the browser wallets. A keyfile the
new build has saved cannot be read by the build before it, so after such a
change a rollback does not bring back the wallets opened since: fix
forward.

The faucet's format 47 and 48 readers (`Wallet::from_faucet_keyfile`) show
the pattern. Formats 48 and 49 each added fields to the wallet's contacts.
Each reader keeps a frozen copy of the old part, `Contacts47` and
`Contacts48` (`crates/wallet/src/contacts.rs`), with exactly the fields that
format wrote, in their order, since bincode encodes fields by position. The
saved structs are generic over that part (`Persisted<P, C>`,
`SavedAccount<P, C>`), so the rest decodes unchanged, and `From<Contacts47>`
and `From<Contacts48>` for `Contacts` fill the new fields with empty values.
The leading format number chooses the decoder. The converted state then
passes the same `Wallet::build` checks as a current keyfile, so the old file
is validated, not trusted. Opening writes nothing; the next save writes
format 49. Its test,
`format_47_and_48_faucet_keyfiles_retain_the_signed_pending_transaction`,
opens the keyfiles the format 47 and 48 builds wrote and checks that each
equals the format 49 fixture of the same wallet, re-encodes to it byte for byte, keeps the signed
pending transaction, and refuses the file truncated or extended. That
reader serves the faucet alone; under this rule the same reader goes into
every open and restore.

A keyfile or backup format change therefore ships with:

- a reader of the previous format, chained before the readers already
  there, so a keyfile of any format since the last reset steps forward to
  the current one;
- a regression test that opens a keyfile and restores a backup written in
  the previous format, from fixtures the build before the change wrote
  (`scripts/regenerate-pending-fixture.py` makes the keyfile fixtures
  `crates/wallet/tests/fixtures/pending-format<N>-no-sent.bin` this way),
  never bytes the new code encodes, which would test it against itself. It
  checks that the identity, balance, history and pending signed state come
  through and that the next save writes the current format.

Because the faucet's wallet opens after such a change, the change needs no
new `nonce` on the main demo ([the nonce rule](#the-nonce-rule)); the other
changes that rule lists still do.

**Network identity stays fixed.** Staging's
[network identity](docs/consensus.md#network-identity) covers
`CONSENSUS_VERSION` (bumped by any change to a hash preimage, wire format,
ingest rule or relation), `uniqueness_window`, `max_anchor_age`, the
sequencing mode, the DA `marker`, the validator key and the `nonce`. The
staging upgrade refuses a build that changes it. Feedback that needs such a
change waits, batched with others, until a reset is worth its cost, or gets
one: a `Deploy staging` dispatch with `reset_staging_network=true`,
announced to testers beforehand. A reset ends the old network. Testers lose
their coins on it, their browser wallet (refused as another network's; it
offers to save itself as a file or start anew), the courier's backups and
mailboxes, tips to X handles still in escrow, withdrawal claims and
post-gate tokens, and their faucet enrolment (their accounts may sign in
again on the new network).

**Node stores.** Each node-side store refuses data it cannot read. The
staging upgrade cannot carry such data forward: it has no step that moves
data aside or re-syncs, it refuses a change to any `data_dir`
(`deploy/staging/preserve-network.py`), so a new directory per store format
fails it too, and a failed upgrade restores the previous release. So:

- State that nothing can rebuild needs a migration in the same change,
  reading the previous format: the bridge store (`STORE_FORMAT` in
  `crates/node/src/bridge.rs`: the withdrawal claim log, and the post
  gate's key and issuance record); the courier's mailboxes and backups
  (`crates/node/src/courier.rs`, which has no format number yet, so a
  layout change adds one); the publisher's signed-block log and queue
  (`bundles.jsonl`, `queue.bin`); the faucet's token secret and its
  enrolment, spent-token and welcome records (`tokens.key`, `issued.json`,
  `spent.json`, `welcomed.json`, and the window they are for, `window.json`,
  beside its wallet in `[faucet] data_dir`, JSON with no format number); the names registry (`BOOK_FORMAT` in
  `crates/cli/src/names.rs`) with its `used.bin` and escrow accounts; and
  the Lightning payout log (`LOG_FORMAT` in
  `crates/cli/src/lightning/mod.rs`).
- State rebuilt from other state may keep the refuse-and-rebuild behaviour.
  The publisher index (`publisher-index.sqlite`, `INDEX_FORMAT`) is emptied
  and rebuilt from the signed log by the node itself. The ledger
  (`SIDECAR_FORMAT` in `crates/core/src/ledger/mod.rs`) is rebuilt by a
  re-sync from the DA chain and the publisher's signed-block log, provided
  the publisher's directory is kept
  ([sequencer recovery](docs/consensus.md#sequencer-recovery-indexing-and-service-limits)).
  The staging upgrade does not re-sync, though: it runs the node under
  `ledger_start_permit` with no permit, so a refused ledger stops it
  (status 65) and the release is rolled back. A ledger format change
  therefore adds that re-sync to the staging upgrade, keeping the publisher
  directory (`queue.bin`, `bundles.jsonl` and `da-publications.json` in
  place), or ships a migration.
  The publication index (`publications.jsonl`, `INDEX_FILE` in
  `crates/node/src/publications.rs`) and its block dates
  (`publication-dates.jsonl`, `DATES_FILE`: the median time past by which
  the bridge judges withdrawal claims after a close) sit in the ledger's
  directory, have no format number, and fail startup on a line they cannot
  parse. The same re-sync rebuilds both, the index from the DA scan and the
  dates from the scanned blocks' headers; a node that keeps the index but
  loses the dates reads them again from the headers once a bridge asks
  for them (`date_carriers`).
  So a change to either takes the ledger's path above. Both must also stay
  readable by the previous binary, which a failed upgrade restarts on the
  same directory and which opens both at startup: a new field in either is
  one that binary skips, and anything else goes into a file of its own, as
  the dates did.

**Browser storage.** Beside the keyfile, the browser keeps data a tester
would miss: the wallet-scoped metadata in `localStorage`
(`web/client/src/wallet-metadata.js`: queued payments, Lightning payouts in
flight, tip payouts still owed, asked requests, payee labels), the app-data
blob the keyfile and backup carry (`web/client/src/app-data.js`: labels,
request history and gift secrets), and other keys such as earned withdrawal
tokens ([web app: Storage](web/README.md#storage)). Earlier builds dropped
such data on a storage change: flat keys of older builds are never read,
retired keys are deleted, and a blob of another `APP_DATA_VERSION` decodes
as empty. Under this rule a change to a key, its namespace or scope, or the
blob's version carries the existing values over on first open, as the move
from former network scopes in `wallet-metadata.js` and the legacy gift
records in `web/client/src/given-gifts.js` do, with a test that starts from
storage as the previous build left it.

**Faucet sign-ins.** An account enrols once per campaign (on staging, once
per 28-day window of its repeating campaign), and the faucet keeps its
enrolments across restarts and upgrades within it. Once testers use it, no
deploy, and no step after one, frees sign-ins so that a maintainer's own
GitHub or X account can enrol again: those records are testers' funding
too. Test sign-ins with accounts kept for testing.
