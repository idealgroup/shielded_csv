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
  Python 3, Node.js 22 and loopback sockets. The extracted L2 app smoke uses the
  real server/local modules with stand-ins for npm packages; it needs no npm
  install or external service. CI provisions Node before running this suite.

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
book to a public GitHub Pages site ([workflow](.github/workflows/book.yml)).
Anything added to `SUMMARY.md` or linked from a page in it becomes public.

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
| L2 first-install recovery / startup storage layout | `cargo test --locked -p glass-cli --test deploy_l2_startup` | The real node binary writes its startup data; the deployment checker must accept unused pre/post-checkpoint state. Run `python3 -m unittest discover -s deploy/tests` for setup, recovery and rejection cases too. |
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
3. When CI passes, merge by hand. Merging deploys `main`.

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
a consensus bump, a new `KEYFILE_FORMAT` (the faucet's wallet is a keyfile),
and any change to `[genesis_deposit]`. None of these is in the identity.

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

Use memory DA for development (the default in
[the example config](config/glass_coins.example.toml)).
[Mutinynet config](config/mutinynet.toml) and [deployment](.github/workflows/deploy.yml)
perform real external operations; running tests does not authorize either.
`da = "regtest"` runs against a local `bitcoind -regtest` instead (`[bitcoind]`
in the config). One ignored test starts its own `bitcoind` (it must be on the
`PATH`) and takes a withdrawal through to a mined payout transaction:

```sh
cargo test -p glass-cli --test regtest_withdrawal -- --ignored --nocapture
```
