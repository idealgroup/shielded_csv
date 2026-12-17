---
name: shielded-csv-wallet
description: Change or debug Shielded CSV create-coin, publish, ratchet, deliver, receive, pay, keyfile recovery, or shared CLI/WASM payment flows. Use for wallet state and payment orchestration work.
---

# Wallet flow changes

Read [wallet lifecycle](../../../docs/wallet.md) and the relevant part of
[payment objects](../../../docs/protocol.md). Commands run from the repo root.

1. Trace the caller through `WalletService` in `crates/wallet/src/service.rs`,
   `Wallet` in `wallet.rs`, and the account transition in core. CLI and WASM
   delegate to the same service; place shared behavior there. Each `Wallet`
   transition runs its spec relation and stores the returned account proof.
2. Trace persistence around every external call. `publish` stores the signed
   pending sigil before submission. A retry sends identical bytes; account
   mutation while pending is refused. `UnknownAnchor` keeps it pending;
   `StaleAnchor` requires authenticated death evidence before replacement.
   Never clear pending state merely because a request timed out.
3. Trace receipt through `SentCoin::check`, the pinned validator and history
   proof, recipient opening, and coin-ID replay check. A `CoinCode` is only
   the sender's handle. A coin's time is its finalisation's publication ledger.
4. For recovery changes, preserve the persisted pending sigil and its
   exclusion range, the account proof, coin witnesses, and counters. The seed
   does not restore the full wallet. `Wallet::build` reconstructs keys and
   validates coin roots, the account proof and pending fields; a keyfile
   schema change bumps `KEYFILE_FORMAT` (no migration while the protocol has
   no users).
5. Reproduce the affected flow with in-memory DA and local storage. Run
   `cargo test --locked -p shielded-csv-wallet` and
   `cargo test --locked -p shielded-csv-cli --test wallet_service`.
   For handoff or CLI changes also run the `cli_flow` and `cli_receive` targets;
   for portability changes follow the [WASM check](../../../CONTRIBUTING.md#browser-target).

Report the observable behavior, retry/reload failure case, and checks run. Avoid
printing keyfile contents or secrets. Keep the [proof limitations](../../../docs/status.md)
explicit when describing what a successful payment demonstrates.
