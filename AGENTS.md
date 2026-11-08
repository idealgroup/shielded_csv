# Glass Coins: working context

Rust workspace implementing an experimental private payment protocol over the
Bitcoin Taproot annex. Start with this map; open only the references your task
needs. Edit this file directly; `CLAUDE.md` and `GEMINI.md` are symlinks to it.

## Non-negotiables

- Keep the security claims honest: recursive PCD proofs are stubs, `mint` is
  unbacked demo issuance, and this is unaudited software for test funds only.
- Preserve protocol commitments and verification boundaries. Changes to hash
  preimages, wire/persistence formats, consensus, or signing need explicit
  compatibility reasoning and regression evidence. Use the existing primitives.
  The protocol has no users yet, so the wallet keyfile and the node's on-disk
  formats may change freely: bump `KEYFILE_FORMAT` or the store's format
  constant; old keyfiles need no migration, and old data directories are
  refused (exit 65) and re-synced.
- Protect wallet secrets and pending signed state. Never log seeds, keys, nonces,
  or keyfile contents. Live publication and deployment need task authorization.
- Keep `glass-core` synchronous and network-free; keep core and wallet usable on
  wasm32. Shared payment orchestration belongs in `glass-wallet::WalletService`.
- Verify changed behavior and update its local documentation. Report checks
  actually run and any gaps; a passing demo does not establish protocol security.
- Mark any GitHub comment, review, or PR/issue text written by an AI agent as
  AI-written (e.g. a "🤖 Generated with …" line); never post it as the user's own words.
- Keep tracked explanations self-contained. Describe current behavior and its
  rationale; private conversations and ignored scratch notes are not references.

## Find the context

| Task | Read | Code |
| --- | --- | --- |
| Locate a component / change a service | [Architecture](docs/architecture.md), [HTTP API](API.md) | `crates/{core,wallet,node,cli,wallet-wasm}` |
| Change bundles, sigils, coins, hashing | [Protocol formats](docs/protocol.md) | `crates/core/src/{claim,hash.rs,wire.rs}` |
| Change consensus, history, proof serving | [Consensus](docs/consensus.md) | `crates/core/src/{ledger,vrpc,archive}` |
| Change payments, retries, keys, recovery | [Wallet lifecycle](docs/wallet.md) | `crates/wallet/src/{wallet,service,storage}.rs` |
| Change the browser wallet app or its deploy | [Web app](web/README.md) | `web/`, `deploy/`, `.github/workflows/deploy.yml` |
| Change the Delta Chat bot wallet, its mini-app or desktop app | [Chat wallet](docs/chat-wallet.md), [Desktop app](desktop/README.md) | `crates/chat-bot`, `web/xdc`, `desktop/` |
| Change the Telegram Mini App wallet or its relay bot | [Telegram wallet](docs/telegram-wallet.md) | `web/telegram`, `crates/tg-relay` |
| Change contacts between browser and Telegram wallets | [Wallet contacts](docs/wallet-contacts.md) | `web/client/src/{courier-inbox,client-wallet}.js` |
| Change relations / check spec conformance | [Relations](docs/relations.md), [local spec](docs/spec.md), [status and gaps](docs/status.md) | `crates/core/src/relations` |
| Build, test, or contribute | [Contributing](CONTRIBUTING.md) | `.github/workflows/ci.yml`, `crates/cli/tests` |
| Configure a harness / maintain skills | [Agent workflow](docs/agent-workflow.md) | `.agents/skills` |

## Verify

Run from the repository root (Rust 1.89+):

```sh
cargo fmt --all -- --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```

Choose focused tests and additional target checks from [CONTRIBUTING.md](CONTRIBUTING.md).
The three optional domain skills in [.agents/skills](.agents/skills) guide consensus
changes, wallet flows, and spec reviews; their bodies load only when needed.
