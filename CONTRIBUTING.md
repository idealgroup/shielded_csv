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
- To move to a newer Rust, change `channel` in rust-toolchain.toml in a PR of its
  own that also fixes whatever new lints and formatting the checks below report.
  Nothing else names the version. If `nix develop` cannot find it, update
  rust-overlay (`nix flake update rust-overlay`) in the same PR.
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
| Faucet | `cargo test --locked -p glass-cli --lib --test faucet faucet` and `cargo test --locked -p glass-wallet --lib faucet_tokens` | A campaign's claim tokens per login and one wallet (a first token good any day and paid more, a day's token spent once and only that day), a late sign-in getting the days left, a restored wallet finding its sign-in, enrolment places by the day and the cap, an account made after the cutoff turned away, the welcome budget, the secret and records deleted when the campaign is over, records across a restart, login state and cookie, payout through the courier, an empty faucet; the wallet's seed-derived token requests and its check of the faucet's responses |
| L2 first-install recovery / startup storage layout | `cargo test --locked -p glass-cli --test deploy_l2_startup` | The real node binary writes its startup data; the deployment checker must accept unused pre/post-checkpoint state. Run `python3 -m unittest discover -s deploy/tests` for setup, recovery and rejection cases too. |
| Withdrawals / bridge | `cargo test --locked -p glass-core claim::withdrawal -p glass-node bridge` and `cargo test --locked -p glass-cli --test wallet_service withdrawal --test cli_flow withdrawal` | Commitment domain and key pinning, policy refusals, a claim acknowledged then paid at depth, a dead sigil expiring, the bridge reopened from its log, the wallet's keyfile keeping the opening and outcome |
| Publisher / HTTP / DA | `cargo test --locked -p glass-node` | Submit error classes, publisher identity, scanning and config |
| Service latency, node memory | `load/profile.sh vrpc -e MODE=ramp` ([load/README.md](load/README.md)) | p95 per VU level against the thresholds, RSS and fds per run; needs k6 |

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
