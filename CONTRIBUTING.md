# Contributing

Start with the [project map](AGENTS.md), then read the guide for the component you
are changing. [Status](docs/status.md) distinguishes executable checks from the
missing proof system; preserve that distinction in code, tests, and explanations.

## Environment

- Rust 1.89 or newer, with `rustfmt` and `clippy` (workspace MSRV in
  [Cargo.toml](Cargo.toml)). CI uses stable Rust.
- Native tests use in-memory DA and local HTTP servers. They need loopback sockets
  and temporary storage, but no Bitcoin node, funded key, or external service.
- The first Cargo run needs registry access unless dependencies are cached.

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
| Faucet | `cargo test --locked -p glass-cli --lib --test faucet faucet` | Once-a-day limit per login, login state and cookie, payout through the courier, an empty faucet |
| Publisher / HTTP / DA | `cargo test --locked -p glass-node` | Submit error classes, publisher identity, scanning and config |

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
rustup target add wasm32-unknown-unknown
scripts/build-wasm.sh
```

[The build script](scripts/build-wasm.sh) documents the required WASM-capable C
compiler and libc headers, and installs the `wasm-bindgen-cli` version matching
[the binding crate](crates/wallet-wasm/Cargo.toml). It can provision the C toolchain
with Nix; outside Nix, set the documented compiler/header variables.
`scripts/build-wasm.sh web/client/pkg` builds the package the [web app](web/README.md)
loads; CI builds it and the app bundle on every pull request. Report a
missing toolchain as an unrun check. A build alone is not a browser runtime test.

`npm test` (in `web/`) runs the chat wallet end to end in Node: two apps in
worker threads on the real wallet module and wasm, a bridge between them
answering as the Rust bridge does, and the local node under them (started
from `target/{release,debug}/glass` or `$GLASS_BIN` when none is running). It
covers what the Rust tests cannot: the app's own cycles, their timing, and the
hand-over of a proof from the payer's app to the payee's, with an app closed
and opened again, and one wallet shared by two devices of a profile. It also
runs the Telegram wallet (`test/telegram.test.mjs`): two Mini Apps on a fake
Telegram, the real relay bot (built with `cargo build -p glass-tg-relay` when
no binary is found, or `$TG_RELAY_BIN`) and the same node. The files
run one at a time, since a file that starts the node stops it at its end. See
`web/test/` and [the chat wallet guide](docs/chat-wallet.md).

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
